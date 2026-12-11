//! TUI key dispatch (upstream Ink `approvalAction.test.ts`, `approvalPromptPaging`, composer keys).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use hermes_cli::history::FileHistory;
use hermes_cli::tui::keys::{self, Effect, Input};
use hermes_cli::tui::state::{App, Prompt, SessionRow, Sessions};
use hermes_cli::tui::{theme::Theme, view};
use serde_json::json;

fn setup() -> (tempfile::TempDir, App, Input) {
    let dir = tempfile::tempdir().unwrap();
    let input = Input::new(FileHistory::open(dir.path().join("h")), Vec::new());
    let mut app = App::new(true, false);
    app.load_snapshot(&json!({"session_id": "s1", "replay_epoch": "e", "messages": []}));
    (dir, app, input)
}

fn press(app: &mut App, input: &mut Input, code: KeyCode, m: KeyModifiers) -> Option<Effect> {
    keys::handle_key(app, input, KeyEvent::new(code, m), 20)
}

fn k(app: &mut App, input: &mut Input, code: KeyCode) -> Option<Effect> {
    press(app, input, code, KeyModifiers::NONE)
}

fn approval(app: &mut App, choices: &[&str], command: &str) {
    app.prompts.clear();
    app.apply(&json!({"type": "approval.request", "session_id": "s1", "payload": {
        "kind": "approval", "prompt_id": "p", "command": command, "description": "d", "choices": choices}}));
}

fn chose(e: Option<Effect>) -> Option<String> {
    match e {
        Some(Effect::Respond {
            answer,
            steer: None,
            ..
        }) => Some(answer),
        _ => None,
    }
}

#[test]
fn approval_number_keys_esc_and_enter() {
    let (_d, mut app, mut input) = setup();
    let all = ["once", "session", "always", "deny"];
    for (key, want) in [
        ('1', "once"),
        ('2', "session"),
        ('3', "always"),
        ('4', "deny"),
    ] {
        approval(&mut app, &all, "x");
        assert_eq!(
            chose(k(&mut app, &mut input, KeyCode::Char(key))).as_deref(),
            Some(want)
        );
    }
    approval(&mut app, &all, "x");
    for key in ['0', '6', '9', 'a', ' '] {
        assert_eq!(
            k(&mut app, &mut input, KeyCode::Char(key)),
            None,
            "{key} is a no-op"
        );
    }
    assert_eq!(
        chose(k(&mut app, &mut input, KeyCode::Esc)).as_deref(),
        Some("deny")
    );
    assert_eq!(
        chose(press(
            &mut app,
            &mut input,
            KeyCode::Char('c'),
            KeyModifiers::CONTROL
        ))
        .as_deref(),
        Some("deny")
    );
    // Enter confirms the selection; arrows clamp at the edges.
    k(&mut app, &mut input, KeyCode::Up);
    assert_eq!(
        chose(k(&mut app, &mut input, KeyCode::Enter)).as_deref(),
        Some("once")
    );
    for _ in 0..3 {
        k(&mut app, &mut input, KeyCode::Down);
    }
    assert_eq!(
        chose(k(&mut app, &mut input, KeyCode::Enter)).as_deref(),
        Some("deny")
    );
}

#[test]
fn approval_reduced_choice_sets() {
    let (_d, mut app, mut input) = setup();
    approval(&mut app, &["once", "session", "deny"], "x");
    assert_eq!(
        chose(k(&mut app, &mut input, KeyCode::Char('3'))).as_deref(),
        Some("deny")
    );
    // Smart DENY: once + deny (+ tell).
    approval(&mut app, &["once", "deny"], "x");
    let Some(Prompt::Approval(a)) = app.prompts.first() else {
        panic!()
    };
    assert_eq!(a.rows, vec!["once", "deny", "tell"]);
    assert_eq!(
        chose(k(&mut app, &mut input, KeyCode::Char('2'))).as_deref(),
        Some("deny")
    );
}

#[test]
fn approval_tell_escape_returns_to_choices() {
    let (_d, mut app, mut input) = setup();
    approval(&mut app, &["once", "deny"], "x");
    k(&mut app, &mut input, KeyCode::Char('3'));
    k(&mut app, &mut input, KeyCode::Esc);
    let Some(Prompt::Approval(a)) = app.prompts.first() else {
        panic!()
    };
    assert!(a.telling.is_none(), "Esc leaves typing without answering");
    k(&mut app, &mut input, KeyCode::Char('3'));
    assert_eq!(
        k(&mut app, &mut input, KeyCode::Enter),
        None,
        "empty instruction answers nothing"
    );
}

#[test]
fn approval_long_command_pages_with_v() {
    let (_d, mut app, mut input) = setup();
    let cmd: String = (1..=25).map(|i| format!("line{i}\n")).collect();
    approval(&mut app, &["once", "deny"], cmd.trim_end());
    let theme = Theme::new(hermes_cli::skin::Skin::builtin("default").unwrap());
    let text = |app: &App| {
        let Some(Prompt::Approval(a)) = app.prompts.first() else {
            panic!()
        };
        view::approval_lines(a, &theme, 80)
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let first = text(&app);
    assert!(
        first.contains("line10") && !first.contains("line11"),
        "{first}"
    );
    assert!(first.contains("lines 1–10 of 25 · press v to see the rest before choosing"));
    k(&mut app, &mut input, KeyCode::Char('v'));
    k(&mut app, &mut input, KeyCode::Char('v'));
    let last = text(&app);
    assert!(
        last.contains("line25")
            && last.contains("lines 21–25 of 25 (end) · press v to go back to the top"),
        "{last}"
    );
    k(&mut app, &mut input, KeyCode::Char('v'));
    assert!(
        text(&app).contains("lines 1–10 of 25"),
        "paging wraps to the top"
    );
}

#[test]
fn clarify_multi_select_answers_json_list_and_esc_cancels() {
    let (_d, mut app, mut input) = setup();
    app.apply(&json!({"type": "clarify.request", "session_id": "s1", "payload": {
        "kind": "clarify", "prompt_id": "c", "question": "Pick", "choices": ["a", "b", "c"], "multi_select": true}}));
    k(&mut app, &mut input, KeyCode::Char('1'));
    k(&mut app, &mut input, KeyCode::Char('3'));
    k(&mut app, &mut input, KeyCode::Char('1'));
    k(&mut app, &mut input, KeyCode::Down);
    k(&mut app, &mut input, KeyCode::Char(' '));
    assert_eq!(
        chose(k(&mut app, &mut input, KeyCode::Enter)).as_deref(),
        Some(r#"["c","b"]"#)
    );
    app.prompts.clear();
    app.apply(
        &json!({"type": "clarify.request", "session_id": "s1", "payload": {
        "kind": "clarify", "prompt_id": "d", "question": "Name?", "choices": []}}),
    );
    k(&mut app, &mut input, KeyCode::Char('x'));
    assert_eq!(
        k(&mut app, &mut input, KeyCode::Esc),
        None,
        "Esc first leaves typing"
    );
    assert_eq!(
        chose(k(&mut app, &mut input, KeyCode::Esc)).as_deref(),
        Some(""),
        "then cancels"
    );
}

#[test]
fn ctrl_c_clears_then_interrupts_or_quits() {
    let (_d, mut app, mut input) = setup();
    let ctrl = KeyModifiers::CONTROL;
    input.composer.set("draft");
    assert_eq!(press(&mut app, &mut input, KeyCode::Char('c'), ctrl), None);
    assert!(input.composer.is_empty());
    app.running = true;
    assert_eq!(
        press(&mut app, &mut input, KeyCode::Char('c'), ctrl),
        Some(Effect::Interrupt)
    );
    app.running = false;
    assert_eq!(
        press(&mut app, &mut input, KeyCode::Char('c'), ctrl),
        Some(Effect::Quit)
    );
    input.composer.set("x");
    assert_eq!(
        press(&mut app, &mut input, KeyCode::Char('d'), ctrl),
        None,
        "Ctrl+D exits only from an empty composer"
    );
    input.composer.clear();
    assert_eq!(
        press(&mut app, &mut input, KeyCode::Char('d'), ctrl),
        Some(Effect::Quit)
    );
}

#[test]
fn multiline_input_and_history_navigation() {
    let (_d, mut app, mut input) = setup();
    for c in "one\\".chars() {
        k(&mut app, &mut input, KeyCode::Char(c));
    }
    assert_eq!(
        k(&mut app, &mut input, KeyCode::Enter),
        None,
        "trailing backslash continues"
    );
    k(&mut app, &mut input, KeyCode::Char('2'));
    press(&mut app, &mut input, KeyCode::Enter, KeyModifiers::ALT);
    k(&mut app, &mut input, KeyCode::Char('3'));
    assert_eq!(
        k(&mut app, &mut input, KeyCode::Enter),
        Some(Effect::Submit("one\n2\n3".into()))
    );
    for c in "second".chars() {
        k(&mut app, &mut input, KeyCode::Char(c));
    }
    k(&mut app, &mut input, KeyCode::Enter);
    for c in "dra".chars() {
        k(&mut app, &mut input, KeyCode::Char(c));
    }
    k(&mut app, &mut input, KeyCode::Up);
    assert_eq!(input.composer.text, "second");
    k(&mut app, &mut input, KeyCode::Up);
    assert_eq!(input.composer.text, "one\n2\n3");
    k(&mut app, &mut input, KeyCode::Down);
    k(&mut app, &mut input, KeyCode::Down);
    assert_eq!(
        input.composer.text, "dra",
        "walking past the newest entry restores the draft"
    );
    assert_eq!(input.history.entries(), ["one\n2\n3", "second"]);
}

#[test]
fn session_switcher_filters_and_resumes() {
    let (_d, mut app, mut input) = setup();
    let row = |id: &str, title: &str| SessionRow {
        id: id.into(),
        title: title.into(),
        source: "cli".into(),
        message_count: 2,
        running: false,
        preview: String::new(),
    };
    app.sessions = Some(Sessions {
        rows: vec![
            row("a1", "Alpha"),
            row("b2", "Beta"),
            row("c3", "Gamma beta"),
        ],
        ..Default::default()
    });
    for c in "BETA".chars() {
        k(&mut app, &mut input, KeyCode::Char(c));
    }
    assert_eq!(app.sessions.as_ref().unwrap().visible().len(), 2);
    k(&mut app, &mut input, KeyCode::Down);
    assert_eq!(
        k(&mut app, &mut input, KeyCode::Enter),
        Some(Effect::Resume("c3".into()))
    );
    assert!(app.sessions.is_none());
    assert_eq!(
        press(
            &mut app,
            &mut input,
            KeyCode::Char('x'),
            KeyModifiers::CONTROL
        ),
        Some(Effect::OpenSessions)
    );
}

#[test]
fn status_line_collapses_context_on_narrow_terminals() {
    let (_d, mut app, _input) = setup();
    app.model = "m".into();
    app.usage.context_used = 12_300;
    app.usage.context_max = 200_000;
    let theme = Theme::new(hermes_cli::skin::Skin::builtin("default").unwrap());
    let wide = view::status_line(&app, &theme, 100, 0).to_string();
    assert!(
        wide.contains("12.3k/200k ") && wide.contains("░ 6%"),
        "{wide}"
    );
    let narrow = view::status_line(&app, &theme, 60, 0).to_string();
    assert!(
        narrow.contains("12.3k tok") && !narrow.contains('░'),
        "{narrow}"
    );
    assert_eq!(view::compact_number(950), "950");
    assert_eq!(view::compact_number(1_000), "1k");
    assert_eq!(view::compact_number(2_500_000), "2.5M");
}
