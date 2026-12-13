//! The native REPL (upstream classic prompt_toolkit CLI) and single-query mode (`-q`, `-z`).
//! Every turn runs in the profile's owner; this process renders events and answers prompts.

use crate::chat::{Chat, SINGLE_QUERY_CLARIFY, TurnEnd, TurnUi};
use crate::launch::Launch;
use crate::slash::{self, Action, SlashCtx};
use crate::text::t;
use futures::future::BoxFuture;
use reedline::{
    ColumnarMenu, Completer, EditCommand, Emacs, KeyCode, KeyModifiers, MenuBuilder, Prompt,
    PromptEditMode, PromptHistorySearch, Reedline, ReedlineEvent, ReedlineMenu, Signal, Span,
    Suggestion, ValidationResult, Validator, default_emacs_keybindings,
};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// How a single query prints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OneShotMode {
    /// `-z`: only the final response text.
    Final,
    /// `-Q`: final response, `session_id:` on stderr.
    Quiet,
    /// `-q` without a TTY: query label, streamed output, exit summary.
    Verbose,
    /// `--format stream-json`: one JSON object per event, then a result line.
    StreamJson,
}

/// C0/C1 controls (and DEL) except `\n`/`\t`: model and tool text must not move the cursor,
/// erase lines or reach the clipboard (OSC 52) before we add our own SGR codes.
fn is_unsafe_control(c: char) -> bool {
    (c.is_control() && c != '\n' && c != '\t') || c == '\u{7f}'
}

/// `s` without terminal controls (borrowed when already clean).
fn strip_controls(s: &str) -> Cow<'_, str> {
    if s.chars().any(is_unsafe_control) {
        Cow::Owned(s.chars().filter(|&c| !is_unsafe_control(c)).collect())
    } else {
        Cow::Borrowed(s)
    }
}

/// An event payload with every string stripped of terminal controls (borrowed when clean).
fn clean_payload(v: &Value) -> Cow<'_, Value> {
    fn dirty(v: &Value) -> bool {
        match v {
            Value::String(s) => s.chars().any(is_unsafe_control),
            Value::Array(a) => a.iter().any(dirty),
            Value::Object(o) => o.values().any(dirty),
            _ => false,
        }
    }
    fn clean(v: &mut Value) {
        match v {
            Value::String(s) => {
                if let Cow::Owned(c) = strip_controls(s) {
                    *s = c;
                }
            }
            Value::Array(a) => a.iter_mut().for_each(clean),
            Value::Object(o) => o.values_mut().for_each(clean),
            _ => {}
        }
    }
    if !dirty(v) {
        return Cow::Borrowed(v);
    }
    let mut c = v.clone();
    clean(&mut c);
    Cow::Owned(c)
}

const DIM: &str = "\x1b[2m";
const RST: &str = "\x1b[0m";

/// Where turn output goes: stdout, or reedline's external printer while the prompt stays live
/// (whole lines only; partial streamed text is buffered until its newline).
enum Out {
    Stdout,
    Printer(std::sync::mpsc::SyncSender<String>, String),
}

impl Out {
    fn write(&mut self, s: &str) {
        match self {
            Out::Stdout => {
                print!("{s}");
                let _ = std::io::stdout().flush();
            }
            Out::Printer(tx, buf) => {
                buf.push_str(s);
                while let Some(i) = buf.find('\n') {
                    let line: String = buf.drain(..=i).collect();
                    let _ = tx.send(line.trim_end_matches('\n').to_string());
                }
            }
        }
    }

    fn line(&mut self, s: &str) {
        self.write(&format!("{s}\n"));
    }

    /// Emit a buffered partial line.
    fn flush(&mut self) {
        if let Out::Printer(tx, buf) = self
            && !buf.is_empty()
        {
            let _ = tx.send(std::mem::take(buf));
        }
    }

    /// An error/notice line: stderr when printing to stdout, else through the printer.
    fn err(&mut self, s: &str) {
        match self {
            Out::Stdout => eprintln!("{s}"),
            _ => self.line(s),
        }
    }
}

/// Renders turn events to the terminal.
struct TermUi {
    color: bool,
    stream: bool,
    show_reasoning: bool,
    show_tools: bool,
    streamed: bool,
    in_reasoning: bool,
    single_query: bool,
    approve_single_query: bool,
    json: bool,
    usage: Value,
    out: Out,
    /// REPL: prompt answers arrive as typed lines.
    input: Option<crate::chat::BusyInput>,
}

impl TermUi {
    fn dim(&self, s: &str) -> String {
        if self.color {
            format!("{DIM}{s}{RST}")
        } else {
            s.to_string()
        }
    }
}

fn read_line_blocking(prompt: String) -> BoxFuture<'static, String> {
    Box::pin(async move {
        tokio::task::spawn_blocking(move || {
            print!("{prompt}");
            let _ = std::io::stdout().flush();
            let mut s = String::new();
            let _ = std::io::stdin().read_line(&mut s);
            s.trim().to_string()
        })
        .await
        .unwrap_or_default()
    })
}

/// Next typed line: from the REPL's input channel, else stdin.
fn next_answer(
    input: Option<crate::chat::BusyInput>,
    prompt: String,
    out: &mut Out,
) -> BoxFuture<'static, String> {
    match input {
        Some(b) => {
            out.line(&prompt);
            Box::pin(async move {
                b.rx.lock()
                    .await
                    .recv()
                    .await
                    .unwrap_or_default()
                    .trim()
                    .to_string()
            })
        }
        None => read_line_blocking(prompt),
    }
}

/// Map typed approval input to one of the offered choices (default `deny`).
pub(crate) fn approval_choice(input: &str, choices: &[&str]) -> String {
    let pick = match input.trim().to_lowercase().as_str() {
        "o" | "once" | "y" | "yes" => "once",
        "s" | "session" => "session",
        "a" | "always" => "always",
        _ => "deny",
    };
    if choices.contains(&pick) {
        pick
    } else {
        "deny"
    }
    .to_string()
}

/// Map typed clarify input: a number picks from `choices`, anything else is the free answer.
pub(crate) fn clarify_answer(input: &str, choices: &[String]) -> String {
    match input.trim().parse::<usize>() {
        Ok(n) if n >= 1 && n <= choices.len() => choices[n - 1].clone(),
        _ => input.trim().to_string(),
    }
}

impl TurnUi for TermUi {
    fn event(&mut self, ty: &str, p: &Value) {
        if self.json {
            println!("{}", json!({"type": ty, "payload": p}));
            if ty == "message.complete" {
                self.usage = p["usage"].clone();
            }
            return;
        }
        let p = &*clean_payload(p);
        match ty {
            "message.delta" if self.stream => {
                if self.in_reasoning {
                    self.out.write("\n");
                    self.in_reasoning = false;
                }
                if let Some(t) = p["text"].as_str() {
                    self.out.write(t);
                    self.streamed = true;
                }
            }
            "reasoning.delta" | "thinking.delta" if self.stream && self.show_reasoning => {
                if let Some(t) = p["text"].as_str() {
                    let d = self.dim(t);
                    self.out.write(&d);
                    self.in_reasoning = true;
                }
            }
            "tool.start" if self.show_tools => {
                let name = p["name"].as_str().unwrap_or("tool");
                let preview = p["preview"].as_str().unwrap_or("");
                let l = self.dim(&format!("  ┊ ⚙ {name} {preview}"));
                self.out.line(&l);
            }
            "tool.complete" if self.show_tools => {
                let name = p["name"].as_str().unwrap_or("tool");
                let dur = p["duration_s"]
                    .as_f64()
                    .map(|d| format!(" ({d:.1}s)"))
                    .unwrap_or_default();
                let l = self.dim(&format!("  ┊ ✓ {name}{dur}"));
                self.out.line(&l);
            }
            "notice" | "status.update" if self.stream => {
                let msg = p["message"].as_str().or(p["text"].as_str()).unwrap_or("");
                if !msg.is_empty() {
                    let l = self.dim(msg);
                    self.out.line(&l);
                }
            }
            "btw.complete" | "background.complete" => {
                let head = if ty == "btw.complete" {
                    "💬 btw"
                } else {
                    "✓ background task"
                };
                self.out.flush();
                self.out
                    .line(&format!("{head}: {}", p["text"].as_str().unwrap_or("")));
            }
            "status.update" if matches!(p["kind"].as_str(), Some("goal" | "loop")) => {
                let l = self.dim(p["text"].as_str().unwrap_or(""));
                self.out.line(&l);
            }
            "error" => {
                let msg = format!("Error: {}", p["message"].as_str().unwrap_or(""));
                self.out.err(&msg);
            }
            "message.complete" => {
                self.usage = p["usage"].clone();
                if let Some(err) = p["error"].as_str() {
                    self.out.err(&format!("Error: {err}"));
                }
            }
            _ => {}
        }
    }

    fn notice(&mut self, text: &str) {
        self.out.flush();
        self.out.err(text);
    }

    fn approval<'a>(&'a mut self, p: &'a Value) -> BoxFuture<'a, String> {
        let choices = str_list(&clean_payload(p)["choices"]);
        if self.single_query {
            // `approvals.single_query_mode` (deny | approve).
            let c = if self.approve_single_query {
                "once"
            } else {
                "deny"
            };
            return Box::pin(async move { c.to_string() });
        }
        let cmd = strip_controls(p["command"].as_str().unwrap_or("")).into_owned();
        let desc = strip_controls(p["description"].as_str().unwrap_or("")).into_owned();
        self.out.flush();
        self.out
            .line(&format!("\n⚠️  Dangerous command: {desc}\n    {cmd}"));
        let hint: Vec<String> = choices
            .iter()
            .map(|c| {
                let n = c.chars().next().map_or(0, char::len_utf8);
                format!("[{}]{}", &c[..n], &c[n..])
            })
            .collect();
        let ask = next_answer(
            self.input.clone(),
            format!("    {} > ", hint.join(" / ")),
            &mut self.out,
        );
        Box::pin(async move {
            let input = ask.await;
            let refs: Vec<&str> = choices.iter().map(String::as_str).collect();
            approval_choice(&input, &refs)
        })
    }

    fn clarify<'a>(&'a mut self, p: &'a Value) -> BoxFuture<'a, String> {
        if self.single_query {
            return Box::pin(async { SINGLE_QUERY_CLARIFY.to_string() });
        }
        let p = clean_payload(p);
        let q = p["question"].as_str().unwrap_or("");
        let choices = str_list(&p["choices"]);
        self.out.flush();
        self.out.line(&format!("\n❓ {q}"));
        for (i, c) in choices.iter().enumerate() {
            self.out.line(&format!("   {}. {c}", i + 1));
        }
        let ask = next_answer(self.input.clone(), "   > ".into(), &mut self.out);
        Box::pin(async move { clarify_answer(&ask.await, &choices) })
    }
}

fn str_list(v: &Value) -> Vec<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c.as_str().map(str::to_string))
        .collect()
}

/// Exit code when the owner cannot be reached: 3 for a Python owner, else 1.
fn open_failed(e: hermes_gateway::client::ClientError) -> i32 {
    eprintln!("Error: {e}");
    match e {
        hermes_gateway::client::ClientError::Exit(x) if x.code == 3 => 3,
        _ => 1,
    }
}

fn term_ui(config: &hermes_core::Config, stream: bool, single: bool) -> TermUi {
    let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    TermUi {
        color,
        stream,
        show_reasoning: config.get_bool("display.show_reasoning").unwrap_or(true),
        show_tools: stream && config.get_str("display.tool_progress") != Some("off"),
        streamed: false,
        in_reasoning: false,
        single_query: single,
        approve_single_query: config.get_str("approvals.single_query_mode") == Some("approve"),
        json: false,
        usage: Value::Null,
        out: Out::Stdout,
        input: None,
    }
}

/// Print a final answer that was not streamed (markdown rendered on a TTY).
fn print_final(ui: &mut TermUi, end: &TurnEnd) {
    if ui.streamed {
        ui.out.write("\n");
        ui.out.flush();
        return;
    }
    if end.text.is_empty() {
        return;
    }
    let text = strip_controls(&end.text);
    if ui.color {
        let width = crossterm::terminal::size()
            .map(|(w, _)| w as usize)
            .unwrap_or(100);
        let text = crate::markdown::to_ansi(&crate::markdown::render(&text, width), true);
        ui.out.write(&text);
    } else {
        ui.out.line(&text);
    }
    ui.out.flush();
}

/// Single-query mode: one turn, print per `mode`, exit with `turn_exit_code`.
pub(crate) async fn one_shot(
    launch: Launch,
    query: String,
    image: Option<String>,
    mode: OneShotMode,
    usage_file: Option<PathBuf>,
) -> i32 {
    let home = launch.home.clone();
    let config = hermes_core::Config::load(&home).unwrap_or_default();
    let mut attachments = Vec::new();
    if let Some(img) = image {
        match crate::images::image_part(&crate::images::resolve_path(&img)) {
            Ok(p) => attachments.push(p),
            Err(e) => {
                eprintln!("Error: {e}");
                return 1;
            }
        }
    }
    let started = Instant::now();
    let mut chat = match Chat::open(&home, &launch).await {
        Ok(c) => c,
        Err(e) => return open_failed(e),
    };
    let mut ui = term_ui(&config, mode == OneShotMode::Verbose, true);
    ui.json = mode == OneShotMode::StreamJson;
    if ui.json {
        println!(
            "{}",
            json!({"type": "system", "subtype": "init", "session_id": chat.session_id})
        );
    }
    if mode == OneShotMode::Verbose {
        println!("{} {query}", t("cli.single_query.query_label", &[]));
    }
    let end = match chat.turn(&query, attachments, &mut ui).await {
        Ok(e) => e,
        Err(e) => {
            eprintln!("Error: {e}");
            eprintln!("\nsession_id: {}", chat.session_id);
            return 1;
        }
    };
    let code = end.exit_code();
    match mode {
        OneShotMode::Final | OneShotMode::Quiet => {
            if !end.text.is_empty() {
                println!("{}", end.text);
            }
            if mode == OneShotMode::Quiet {
                eprintln!("\nsession_id: {}", chat.session_id);
            }
        }
        OneShotMode::Verbose => {
            print_final(&mut ui, &end);
            println!(
                "\n{}",
                crate::chat::exit_summary(&home, &chat.session_id, started)
            );
        }
        OneShotMode::StreamJson => {
            println!(
                "{}",
                json!({"type": "result", "subtype": if code == 0 { "success" } else { "error" },
                    "is_error": code != 0, "result": end.text, "session_id": chat.session_id,
                    "usage": ui.usage, "exit_code": code})
            );
        }
    }
    if let Some(path) = usage_file {
        let report = json!({"session_id": chat.session_id, "usage": ui.usage, "exit_code": code,
            "duration_seconds": started.elapsed().as_secs_f64()});
        if let Err(e) = std::fs::write(
            &path,
            serde_json::to_string_pretty(&report).unwrap_or_default(),
        ) {
            eprintln!("Error: cannot write {}: {e}", path.display());
        }
    }
    code
}

/// Slash + skill completion for reedline.
struct SlashCompleter {
    skills: Vec<String>,
}

impl Completer for SlashCompleter {
    fn complete(&mut self, line: &str, pos: usize) -> reedline::CompletionResult {
        let line = &line[..pos.min(line.len())];
        let v: Vec<Suggestion> = slash::complete(line, &self.skills)
            .into_iter()
            .map(|c| Suggestion {
                value: c.text,
                display_override: Some(c.display),
                description: (!c.meta.is_empty()).then_some(c.meta),
                span: Span::new(c.replace_from, pos),
                append_whitespace: true,
                ..Default::default()
            })
            .collect();
        reedline::CompletionResult::fresh(v)
    }
}

/// A trailing `\` continues the line (upstream "Trailing `\` + Enter").
struct BackslashContinues;

impl Validator for BackslashContinues {
    fn validate(&self, line: &str) -> ValidationResult {
        if line.ends_with('\\') {
            ValidationResult::Incomplete
        } else {
            ValidationResult::Complete
        }
    }
}

struct HermesPrompt {
    symbol: String,
}

impl Prompt for HermesPrompt {
    fn render_prompt_left(&self) -> Cow<'_, str> {
        Cow::Borrowed("")
    }
    fn render_prompt_right(&self) -> Cow<'_, str> {
        Cow::Borrowed("")
    }
    fn render_prompt_indicator(&self, _: PromptEditMode) -> Cow<'_, str> {
        Cow::Borrowed(&self.symbol)
    }
    fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
        Cow::Borrowed("  ")
    }
    fn render_prompt_history_search_indicator(&self, h: PromptHistorySearch) -> Cow<'_, str> {
        Cow::Owned(format!("(search: {}) ", h.term))
    }
}

const HOST_EDITOR: &str = "__hermes_editor__";
const HOST_PASTE: &str = "__hermes_paste__";

fn build_editor(home: &Path, multiline_shortcuts: bool, history: &[String]) -> Reedline {
    let mut kb = default_emacs_keybindings();
    let newline = || ReedlineEvent::Edit(vec![EditCommand::InsertNewline]);
    let host = |c: &str| ReedlineEvent::ExecuteHostCommand(c.into());
    let (ctrl, alt) = (KeyModifiers::CONTROL, KeyModifiers::ALT);
    let mut binds = vec![
        (alt, KeyCode::Enter, newline()),
        (KeyModifiers::SHIFT, KeyCode::Enter, newline()),
        (ctrl, KeyCode::Char('l'), ReedlineEvent::ClearScreen),
        (ctrl, KeyCode::Char('q'), ReedlineEvent::CtrlD),
        (ctrl, KeyCode::Char('g'), host(HOST_EDITOR)),
        (alt, KeyCode::Char('g'), host(HOST_EDITOR)),
        (ctrl, KeyCode::Char('v'), host(HOST_PASTE)),
        (alt, KeyCode::Char('v'), host(HOST_PASTE)),
        (
            KeyModifiers::NONE,
            KeyCode::Tab,
            ReedlineEvent::UntilFound(vec![
                ReedlineEvent::Menu("completion_menu".into()),
                ReedlineEvent::MenuNext,
            ]),
        ),
    ];
    if multiline_shortcuts {
        binds.push((ctrl, KeyCode::Char('j'), newline()));
    }
    for (m, k, ev) in binds {
        kb.add_binding(m, k, ev);
    }
    let mut hist = reedline::FileBackedHistory::new(10_000).expect("in-memory history");
    for h in history {
        let _ = reedline::History::save(&mut hist, reedline::HistoryItem::from_command_line(h));
    }
    let menu = ColumnarMenu::default().with_name("completion_menu");
    Reedline::create()
        .with_history(Box::new(hist))
        .with_completer(Box::new(SlashCompleter {
            skills: slash::exec::skill_commands(home),
        }))
        .with_quick_completions(true)
        .with_menu(ReedlineMenu::EngineCompleter(Box::new(menu)))
        .with_validator(Box::new(BackslashContinues))
        .with_edit_mode(Box::new(Emacs::new(kb)))
}

/// The line shown for an owner event that arrives while the REPL is idle at the prompt
/// (side answers, background results, goal/loop status and the turns they chain).
pub(crate) fn idle_event_line(ty: &str, p: &Value) -> Option<String> {
    let text = |k: &str| p[k].as_str().filter(|t| !t.is_empty()).map(str::to_string);
    match ty {
        "btw.complete" => text("text").map(|t| format!("💬 btw: {t}")),
        "background.complete" => text("text").map(|t| format!("✓ background task: {t}")),
        "status.update" if matches!(p["kind"].as_str(), Some("goal" | "loop")) => text("text"),
        "notification.show" => text("text").or_else(|| text("message")),
        "notice" => text("message"),
        "error" => text("message").map(|m| format!("Error: {m}")),
        "message.complete" => text("text"),
        _ => None,
    }
}

/// What the input thread hands the async loop.
enum Input {
    Line(String),
    Paste,
    Eof,
}

/// The reedline input thread: owns the editor and the history file, keeps the prompt live while
/// turns run (output arrives through the external printer) and forwards submitted lines.
fn spawn_input_thread(
    home: PathBuf,
    multiline: bool,
    symbol: String,
    printer: reedline::ExternalPrinter<String>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    tx: tokio::sync::mpsc::UnboundedSender<Input>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut history = crate::history::FileHistory::open(crate::history::path(&home));
        let mut editor = build_editor(&home, multiline, history.entries())
            .with_external_printer(printer)
            .with_break_signal(stop.clone());
        let prompt = HermesPrompt { symbol };
        loop {
            let msg = match editor.read_line(&prompt) {
                Ok(Signal::Success(line)) => {
                    let line = line.replace("\\\n", "\n");
                    if line.trim().is_empty() {
                        continue;
                    }
                    history.push(&line);
                    Input::Line(line)
                }
                Ok(Signal::HostCommand(cmd)) if cmd == HOST_EDITOR => {
                    match crate::editor::compose("") {
                        Ok(t) if !t.trim().is_empty() => {
                            history.push(&t);
                            Input::Line(t)
                        }
                        _ => continue,
                    }
                }
                Ok(Signal::HostCommand(cmd)) if cmd == HOST_PASTE => Input::Paste,
                Ok(Signal::CtrlC(_)) => continue,
                Ok(Signal::CtrlD) | Ok(Signal::ExternalBreak(_)) | Err(_) => Input::Eof,
                Ok(_) => continue,
            };
            let eof = matches!(msg, Input::Eof);
            if tx.send(msg).is_err() || eof || stop.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
        }
    })
}

/// The interactive REPL.
pub(crate) async fn run(launch: Launch, config: hermes_core::Config) -> i32 {
    let home = launch.home.clone();
    let mut chat = match Chat::open(&home, &launch).await {
        Ok(c) => c,
        Err(e) => return open_failed(e),
    };
    let started = Instant::now();
    println!(
        "☤ Hermes Agent ({}) — session {}\nType /help for commands, Ctrl+D to exit.",
        crate::version::line(),
        chat.session_id
    );
    let printer = reedline::ExternalPrinter::<String>::new(4096);
    let print_tx = printer.sender();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (in_tx, mut in_rx) = tokio::sync::mpsc::unbounded_channel::<Input>();
    let symbol =
        crate::skin::Skin::load(&home, &crate::skin::configured_name(&config.tree)).prompt_symbol();
    let thread = spawn_input_thread(
        home.clone(),
        config
            .get_bool("display.cli_multiline_shortcuts")
            .unwrap_or(true),
        symbol,
        printer,
        stop.clone(),
        in_tx,
    );
    let say = |s: &str| {
        for l in s.lines() {
            let _ = print_tx.send(l.to_string());
        }
    };
    // Lines typed mid-turn go to the turn; the pump forwards them while a turn runs.
    let (busy_tx, busy_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let busy_rx = std::sync::Arc::new(tokio::sync::Mutex::new(busy_rx));
    let mut pending_images: Vec<PathBuf> = Vec::new();
    let mut resume_list: Vec<String> = Vec::new();
    let mut queued: Option<(String, Vec<PathBuf>)> =
        launch.initial_prompt.clone().map(|p| (p, Vec::new()));
    'repl: loop {
        let (text, images) = if let Some(q) = queued.take() {
            q
        } else {
            let msg = tokio::select! {
                m = in_rx.recv() => m,
                Some(ev) = chat.client.next_event() => {
                    // Async owner events while idle (btw/background answers, goal/loop turns).
                    if ev["session_id"].as_str().is_none_or(|sid| sid == chat.session_id)
                        && let Some(l) = idle_event_line(ev["type"].as_str().unwrap_or(""), &ev["payload"])
                    {
                        say(&l);
                    }
                    continue;
                }
            };
            let line = match msg {
                Some(Input::Line(l)) => l,
                Some(Input::Paste) => {
                    match crate::images::paste_clipboard_image(&home) {
                        Some(p) => {
                            say(&format!("📎 Pasted clipboard image → {}", p.display()));
                            pending_images.push(p);
                        }
                        None => say("No image found in the clipboard."),
                    }
                    continue;
                }
                Some(Input::Eof) | None => break,
            };
            if line.trim_start().starts_with('/') {
                let config = hermes_core::Config::load(&home).unwrap_or_default();
                let mut ctx = SlashCtx {
                    home: &home,
                    config: &config,
                    chat: &mut chat,
                    busy: false,
                    pending_images: &mut pending_images,
                    resume_list: &mut resume_list,
                };
                let out = slash::execute(&mut ctx, line.trim()).await;
                if !out.output.is_empty() {
                    say(&out.output);
                }
                match out.action {
                    None => continue,
                    Some(Action::Quit) => break 'repl,
                    Some(Action::NewSession(title)) => {
                        match chat.new_session(&launch, title.as_deref()).await {
                            Ok(()) => say(&format!("New session: {}", chat.session_id)),
                            Err(e) => say(&format!("Error: {e}")),
                        }
                        continue;
                    }
                    Some(Action::Clear) | Some(Action::Redraw) => {
                        let _ = print_tx.send("\x1b[2J\x1b[H".into());
                        if out.action == Some(Action::Clear)
                            && let Err(e) = chat.new_session(&launch, None).await
                        {
                            say(&format!("Error: {e}"));
                        }
                        continue;
                    }
                    Some(Action::Resume(id)) => {
                        match chat.resume(&id).await {
                            Ok(()) => say(&format!("Resumed session {}", chat.session_id)),
                            Err(e) => say(&format!("Error: {e}")),
                        }
                        continue;
                    }
                    Some(Action::Interrupt) | Some(Action::Steer(_)) => {
                        say("No turn is running.");
                        continue;
                    }
                    Some(Action::Submit { text, images }) => (text, images),
                }
            } else if let Ok(n) = line.trim().parse::<usize>()
                && n >= 1
                && n <= resume_list.len()
            {
                // Bare number right after a /resume listing picks from it.
                let id = resume_list[n - 1].clone();
                resume_list.clear();
                match chat.resume(&id).await {
                    Ok(()) => say(&format!("Resumed session {}", chat.session_id)),
                    Err(e) => say(&format!("Error: {e}")),
                }
                continue;
            } else {
                (line, std::mem::take(&mut pending_images))
            }
        };
        let mut attachments = Vec::new();
        for p in &images {
            match crate::images::image_part(p) {
                Ok(part) => attachments.push(part),
                Err(e) => say(&e),
            }
        }
        let cfg = hermes_core::Config::load(&home).unwrap_or_default();
        let mut ui = term_ui(&cfg, true, false);
        ui.out = Out::Printer(print_tx.clone(), String::new());
        let busy = crate::chat::BusyInput {
            rx: busy_rx.clone(),
            mode: crate::chat::BusyMode::parse(cfg.get_str("display.busy_input_mode")),
        };
        ui.input = Some(busy.clone());
        // Pump typed lines into the turn while it runs; an Eof ends the REPL after the turn.
        let mut eof = false;
        let result = {
            let turn = chat.turn_with_input(&text, attachments, &mut ui, Some(busy));
            tokio::pin!(turn);
            loop {
                tokio::select! {
                    r = &mut turn => break r,
                    m = in_rx.recv(), if !eof => match m {
                        Some(Input::Line(l)) => { let _ = busy_tx.send(l); }
                        Some(Input::Paste) => {}
                        Some(Input::Eof) | None => eof = true,
                    },
                }
            }
        };
        match result {
            Ok(end) => {
                print_final(&mut ui, &end);
                if cfg.get_bool("display.bell_on_complete") == Some(true) {
                    let _ = print_tx.send("\x07".into());
                }
            }
            Err(e) => say(&format!("Error: {e}")),
        }
        if eof {
            break;
        }
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    drop(in_rx);
    let _ = tokio::task::spawn_blocking(move || thread.join()).await;
    println!(
        "\n{}",
        crate::chat::exit_summary(&home, &chat.session_id, started)
    );
    0
}

#[cfg(test)]
mod tests {

    /// RevCliPkg #5: an injected `\x1b[2K\r` cannot hide the real command; OSC 52 goes inert.
    #[test]
    fn untrusted_text_loses_terminal_controls() {
        assert_eq!(
            strip_controls("rm -rf ~ \x1b[2K\r ls\n\tok"),
            "rm -rf ~ [2K ls\n\tok"
        );
        assert!(matches!(strip_controls("plain ünï"), Cow::Borrowed(_)));
        let p = json!({"text": "a\x1b]52;c;ZXZpbA==\x07b\u{9b}", "n": 1});
        assert_eq!(
            *clean_payload(&p),
            json!({"text": "a]52;c;ZXZpbA==b", "n": 1})
        );
    }

    use super::*;

    #[test]
    fn approval_input_maps_to_offered_choices() {
        let all = ["once", "deny", "session", "always"];
        assert_eq!(approval_choice("o", &all), "once");
        assert_eq!(approval_choice("Session", &all), "session");
        assert_eq!(approval_choice("a", &all), "always");
        assert_eq!(approval_choice("", &all), "deny");
        // Smart-denied prompts offer no "always".
        assert_eq!(approval_choice("a", &["once", "deny"]), "deny");
    }

    #[test]
    fn clarify_number_picks_choice() {
        let c = vec!["red".to_string(), "blue".to_string()];
        assert_eq!(clarify_answer("2", &c), "blue");
        assert_eq!(clarify_answer("9", &c), "9");
        assert_eq!(clarify_answer(" green ", &c), "green");
    }

    #[test]
    fn idle_events_render_async_answers() {
        assert_eq!(
            idle_event_line("btw.complete", &json!({"text": "42"})).as_deref(),
            Some("💬 btw: 42")
        );
        assert_eq!(
            idle_event_line(
                "background.complete",
                &json!({"task_id": "bg_1", "text": "done"})
            )
            .as_deref(),
            Some("✓ background task: done")
        );
        assert_eq!(
            idle_event_line("status.update", &json!({"kind": "goal", "text": "🎯 2/5"})).as_deref(),
            Some("🎯 2/5")
        );
        assert_eq!(
            idle_event_line("status.update", &json!({"kind": "spinner", "text": "x"})),
            None
        );
        assert_eq!(
            idle_event_line("message.complete", &json!({"text": "loop answer"})).as_deref(),
            Some("loop answer")
        );
        assert_eq!(
            idle_event_line("message.delta", &json!({"text": "partial"})),
            None
        );
    }

    #[test]
    fn backslash_continues_line() {
        assert!(matches!(
            BackslashContinues.validate("a \\"),
            ValidationResult::Incomplete
        ));
        assert!(matches!(
            BackslashContinues.validate("a"),
            ValidationResult::Complete
        ));
    }
}
