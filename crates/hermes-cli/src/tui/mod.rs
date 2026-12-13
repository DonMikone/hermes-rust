//! Full-screen ratatui TUI (`--tui` / `display.interface: tui`): a client of the profile's owner
//! over `hermes-gateway-v1`, with feature parity to the REPL (streaming markdown, tool panels,
//! reasoning, approval/clarify dialogs, slash autocomplete, session switching, skins).

pub mod composer;
pub mod keys;
pub mod state;
pub mod theme;
pub mod view;

use crate::chat::{self, Chat};
use crate::history::{self, FileHistory};
use crate::launch::Launch;
use crate::skin::{self, Skin};
use crate::slash::{self, Action, SlashCtx};
use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, Event, KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use hermes_core::Config;
use hermes_gateway::client::{ClientError, DISCONNECTED};
use keys::{Effect, Input};
use ratatui::DefaultTerminal;
use serde_json::{Value, json};
use state::{App, SessionRow, Sessions};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use theme::Theme;
use tokio::sync::mpsc;

/// Frame cap while streaming.
const FRAME: Duration = Duration::from_millis(16);
/// Spinner tick.
const TICK: Duration = Duration::from_millis(80);

/// Run the TUI until the user quits.
pub async fn run(launch: Launch) -> anyhow::Result<ExitCode> {
    let home = launch.home.clone();
    let config = Config::load(&home).unwrap_or_default();
    crate::text::init(&home, &config);
    let chat = open(&home, &launch).await?;
    let started = Instant::now();
    let skills = {
        let h = home.clone();
        tokio::task::spawn_blocking(move || slash::exec::skill_commands(&h))
            .await
            .unwrap_or_default()
    };
    let mut app = new_app(&config);
    app.load_snapshot(&chat.snapshot);
    let input = Input::new(FileHistory::open(history::path(&home)), skills);
    let theme = load_theme(&home, &config);

    let mut terminal = enter()?;
    let (tx, rx) = mpsc::unbounded_channel();
    let paused = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    spawn_input(tx, paused.clone(), stop.clone());
    let mut tui = Tui {
        home,
        launch,
        config,
        chat,
        app,
        input,
        theme,
        pending_images: Vec::new(),
        resume_list: Vec::new(),
        paused,
        disconnected: false,
    };
    let result = tui.event_loop(&mut terminal, rx).await;
    stop.store(true, Ordering::Relaxed);
    leave();
    result?;
    let (home, sid) = (tui.home.clone(), tui.app.stored_id.clone());
    let summary = tokio::task::spawn_blocking(move || chat::exit_summary(&home, &sid, started))
        .await
        .unwrap_or_default();
    println!("\n{summary}");
    Ok(ExitCode::SUCCESS)
}

fn new_app(config: &Config) -> App {
    App::new(
        config.get_bool("display.show_reasoning").unwrap_or(true),
        config.get_bool("display.reasoning_full").unwrap_or(false),
    )
}

fn load_theme(home: &Path, config: &Config) -> Theme {
    Theme::new(Skin::load(home, &skin::configured_name(&config.tree)).for_terminal())
}

/// Connect (starting an owner when absent) and open or resume a `tui` session.
async fn open(home: &Path, launch: &Launch) -> Result<Chat, ClientError> {
    let client = chat::connect(home).await?;
    let api_key = launch
        .policy
        .get("api_key")
        .and_then(Value::as_str)
        .map(str::to_string);
    let (method, mut params) = match launch.resume.as_deref() {
        Some("latest") => ("session.resume", json!({"latest": "tui", "source": "tui"})),
        Some(id) => {
            let id = chat::resolve_resume_target(home, id).unwrap_or_else(|| id.to_string());
            ("session.resume", json!({"session_id": id, "source": "tui"}))
        }
        None => ("session.create", create_params(launch, None)),
    };
    if let Some(k) = &api_key {
        params["api_key"] = json!(k);
    }
    let snapshot = client.rpc(method, params).await?;
    Ok(Chat {
        session_id: snapshot["session_id"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        client,
        home: home.to_path_buf(),
        snapshot,
        api_key,
    })
}

fn create_params(launch: &Launch, title: Option<&str>) -> Value {
    let cwd = std::env::current_dir().ok();
    let mut p = chat::create_params(launch, cwd.as_deref());
    p["source"] = json!("tui");
    if let Some(t) = title {
        p["title"] = json!(t);
    }
    p
}

// ponytail: no mouse capture (keeps native terminal selection); scroll with PageUp/PageDown and
// Shift+↑/↓ instead of the wheel.
fn enter() -> std::io::Result<DefaultTerminal> {
    let terminal = ratatui::try_init()?;
    let mut out = std::io::stdout();
    execute!(out, EnableBracketedPaste)?;
    if crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false) {
        execute!(
            out,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
    }
    Ok(terminal)
}

fn leave() {
    let mut out = std::io::stdout();
    if crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false) {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
    let _ = execute!(out, DisableBracketedPaste);
    ratatui::restore();
}

/// Terminal events on a thread (crossterm's reader is blocking); `paused` hands stdin to an
/// external editor.
fn spawn_input(tx: mpsc::UnboundedSender<Event>, paused: Arc<AtomicBool>, stop: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            if paused.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            match crossterm::event::poll(Duration::from_millis(50)) {
                Ok(false) => {}
                Ok(true) => {
                    let sent = crossterm::event::read().map(|ev| tx.send(ev));
                    if !matches!(sent, Ok(Ok(()))) {
                        return;
                    }
                }
                Err(_) => return,
            }
        }
    });
}

struct Tui {
    home: PathBuf,
    launch: Launch,
    config: Config,
    chat: Chat,
    app: App,
    input: Input,
    theme: Theme,
    pending_images: Vec<PathBuf>,
    resume_list: Vec<String>,
    paused: Arc<AtomicBool>,
    disconnected: bool,
}

impl Tui {
    async fn event_loop(
        &mut self,
        terminal: &mut DefaultTerminal,
        mut rx: mpsc::UnboundedReceiver<Event>,
    ) -> anyhow::Result<()> {
        if let Some(p) = self.launch.initial_prompt.take() {
            self.submit(p).await;
        }
        let mut tick = 0usize;
        let mut ticker = tokio::time::interval(TICK);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut dirty = true;
        let mut last_draw = Instant::now() - FRAME;
        loop {
            if dirty && last_draw.elapsed() >= FRAME {
                terminal.draw(|f| view::draw(f, &self.app, &self.input, &self.theme, tick))?;
                last_draw = Instant::now();
                dirty = false;
            }
            let animate = self.app.running || !self.app.subagents.is_empty();
            let effect = tokio::select! {
                ev = rx.recv() => {
                    dirty = true;
                    match ev {
                        Some(Event::Key(k)) => {
                            let page = terminal.size().map_or(20, |s| s.height.saturating_sub(4)) as usize;
                            keys::handle_key(&mut self.app, &mut self.input, k, page)
                        }
                        Some(Event::Paste(t)) => {
                            keys::handle_paste(&mut self.app, &mut self.input, &t);
                            None
                        }
                        Some(_) => None,
                        None => Some(Effect::Quit),
                    }
                }
                ev = self.chat.client.next_event(), if !self.disconnected => {
                    dirty = true;
                    match ev {
                        Some(frame) => self.app.apply(&frame),
                        None => {
                            self.disconnected = true;
                            self.app.error(DISCONNECTED);
                        }
                    }
                    None
                }
                _ = ticker.tick(), if animate => {
                    tick = tick.wrapping_add(1);
                    dirty = true;
                    None
                }
                _ = tokio::time::sleep_until((last_draw + FRAME).into()), if dirty => None,
            };
            if self.app.needs_resync {
                self.resync().await;
            }
            match effect {
                Some(Effect::Quit) => return Ok(()),
                Some(Effect::Redraw) => terminal.clear()?,
                Some(Effect::OpenEditor) => self.edit(terminal).await?,
                Some(e) => {
                    if self.apply_effect(e).await {
                        return Ok(());
                    }
                }
                None => {}
            }
        }
    }

    /// Run one effect against the owner; `true` quits.
    async fn apply_effect(&mut self, e: Effect) -> bool {
        match e {
            Effect::Submit(text) => self.submit(text).await,
            Effect::Slash(line) => return self.slash(&line).await,
            Effect::Interrupt => self.interrupt().await,
            Effect::Respond {
                kind,
                prompt_id,
                answer,
                steer,
            } => {
                if let Some(t) = steer {
                    self.steer(&t).await;
                }
                let field = if kind == "approval" {
                    "choice"
                } else {
                    "answer"
                };
                let mut params =
                    json!({"session_id": self.chat.session_id, "prompt_id": prompt_id});
                params[field] = json!(answer);
                self.app.settle_prompt(&prompt_id);
                self.rpc(&format!("{kind}.respond"), params).await;
            }
            Effect::OpenSessions => self.open_sessions().await,
            Effect::Resume(id) => self.resume(&id).await,
            Effect::Quit | Effect::Redraw | Effect::OpenEditor => {}
        }
        false
    }

    async fn rpc(&mut self, method: &str, params: Value) -> Option<Value> {
        match self.chat.client.rpc(method, params).await {
            Ok(v) => Some(v),
            Err(e) => {
                if matches!(e, ClientError::Disconnected) {
                    self.disconnected = true;
                }
                self.app.error(e.to_string());
                None
            }
        }
    }

    async fn submit(&mut self, text: String) {
        self.app.user(text.clone());
        if self.app.running {
            match chat::BusyMode::parse(self.config.get_str("display.busy_input_mode")) {
                chat::BusyMode::Steer => return self.steer(&text).await,
                chat::BusyMode::Queue => {}
                chat::BusyMode::Interrupt => self.interrupt().await,
            }
        }
        let mut params = json!({"session_id": self.chat.session_id, "text": text,
            "submission_id": uuid::Uuid::new_v4().to_string()});
        let images = std::mem::take(&mut self.pending_images);
        if !images.is_empty() {
            let mut parts = Vec::with_capacity(images.len());
            for p in &images {
                match crate::images::image_part(p) {
                    Ok(part) => parts.push(part),
                    Err(e) => self.app.error(e),
                }
            }
            params["attachments"] = Value::Array(parts);
        }
        self.rpc("prompt.submit", params).await;
    }

    async fn interrupt(&mut self) {
        let params =
            json!({"session_id": self.chat.session_id, "execution_generation": Value::Null});
        self.rpc("session.interrupt", params).await;
    }

    async fn steer(&mut self, text: &str) {
        let params = json!({"session_id": self.chat.session_id,
            "execution_generation": self.app.execution_generation, "text": text});
        self.rpc("session.steer", params).await;
    }

    async fn slash(&mut self, line: &str) -> bool {
        let base = line
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_start_matches('/')
            .to_lowercase();
        if base == "resume" && line.split_whitespace().nth(1).is_none() {
            self.open_sessions().await;
            return false;
        }
        let out = {
            let mut ctx = SlashCtx {
                home: &self.home,
                config: &self.config,
                chat: &mut self.chat,
                busy: self.app.running,
                pending_images: &mut self.pending_images,
                resume_list: &mut self.resume_list,
            };
            slash::execute(&mut ctx, line).await
        };
        // A command may have changed config (skin, reasoning display, busy mode …).
        if let Ok(c) = Config::load(&self.home) {
            self.app.show_reasoning = c.get_bool("display.show_reasoning").unwrap_or(true);
            self.app.reasoning_full = c.get_bool("display.reasoning_full").unwrap_or(false);
            self.theme = load_theme(&self.home, &c);
            self.config = c;
        }
        if !out.output.trim().is_empty() {
            self.app.system(out.output.trim_end().to_string());
        }
        match out.action {
            Some(Action::Quit) => return true,
            Some(Action::NewSession(title)) => self.new_session(title.as_deref(), false).await,
            Some(Action::Clear) => self.new_session(None, true).await,
            Some(Action::Resume(id)) => self.resume(&id).await,
            Some(Action::Submit { text, images }) => {
                self.pending_images.extend(images);
                self.submit(text).await;
            }
            Some(Action::Interrupt) => self.interrupt().await,
            Some(Action::Steer(t)) => self.steer(&t).await,
            Some(Action::Redraw) | None => {}
        }
        false
    }

    /// Attach to a snapshot result (new or resumed session).
    fn attach(&mut self, snapshot: Value, keep_entries: bool) {
        let old = std::mem::take(&mut self.app.entries);
        self.chat.session_id = snapshot["session_id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        self.app.load_snapshot(&snapshot);
        if keep_entries {
            let new = std::mem::replace(&mut self.app.entries, old);
            self.app.entries.extend(new);
        }
        self.chat.snapshot = snapshot;
    }

    async fn detach(&mut self) {
        let sub = self.chat.snapshot["subscription_id"].as_str().unwrap_or("");
        if !sub.is_empty() {
            let p = json!({"session_id": self.chat.session_id, "subscription_id": sub});
            let _ = self.chat.client.rpc("session.detach", p).await;
        }
    }

    async fn new_session(&mut self, title: Option<&str>, clear: bool) {
        let params = create_params(&self.launch, title);
        if let Some(snap) = self.rpc("session.create", params).await {
            self.detach().await;
            self.attach(snap, !clear);
            if !clear {
                self.app.system("New session started.");
            }
        }
    }

    async fn resume(&mut self, id: &str) {
        let target = chat::resolve_resume_target(&self.home, id).unwrap_or_else(|| id.to_string());
        let mut params = json!({"session_id": target, "source": "tui"});
        if let Some(k) = &self.chat.api_key {
            params["api_key"] = json!(k);
        }
        if let Some(snap) = self.rpc("session.resume", params).await {
            self.detach().await;
            self.attach(snap, false);
        }
    }

    async fn open_sessions(&mut self) {
        let Some(list) = self
            .rpc("session.list", json!({"scope": "stored", "limit": 200}))
            .await
        else {
            return;
        };
        let rows = list["sessions"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| SessionRow {
                id: r["id"].as_str().unwrap_or("").into(),
                title: r["title"].as_str().unwrap_or("").into(),
                source: r["source"].as_str().unwrap_or("").into(),
                message_count: r["message_count"].as_i64().unwrap_or(0),
                running: r["running"].as_bool().unwrap_or(false),
                preview: r["preview"].as_str().unwrap_or("").into(),
            })
            .collect();
        self.app.sessions = Some(Sessions {
            rows,
            ..Default::default()
        });
    }

    /// `session.replay_gap`: replay what was missed, or re-attach when the ring moved on.
    async fn resync(&mut self) {
        self.app.needs_resync = false;
        let params = json!({"session_id": self.chat.session_id,
            "last_sequence": self.app.last_seq, "replay_epoch": self.app.replay_epoch});
        let Some(r) = self.rpc("session.events.since", params).await else {
            return;
        };
        if r["snapshot_required"] == json!(true) {
            let id = self.app.stored_id.clone();
            let mut params = json!({"session_id": id, "source": "tui"});
            if let Some(k) = &self.chat.api_key {
                params["api_key"] = json!(k);
            }
            if let Some(snap) = self.rpc("session.resume", params).await {
                self.attach(snap, false);
            }
            return;
        }
        for ev in r["events"].as_array().into_iter().flatten() {
            self.app.apply(ev);
        }
    }

    /// Ctrl+G: compose the input in `$VISUAL`/`$EDITOR`.
    async fn edit(&mut self, terminal: &mut DefaultTerminal) -> anyhow::Result<()> {
        self.paused.store(true, Ordering::Relaxed);
        let mut out = std::io::stdout();
        disable_raw_mode()?;
        execute!(out, LeaveAlternateScreen, DisableBracketedPaste)?;
        let initial = self.input.composer.text.clone();
        let got = tokio::task::spawn_blocking(move || crate::editor::compose(&initial)).await;
        enable_raw_mode()?;
        execute!(out, EnterAlternateScreen, EnableBracketedPaste)?;
        terminal.clear()?;
        self.paused.store(false, Ordering::Relaxed);
        match got {
            Ok(Ok(text)) => self.input.composer.set(text),
            Ok(Err(e)) => self.app.error(format!("Failed to open editor: {e}")),
            Err(e) => self.app.error(format!("Failed to open editor: {e}")),
        }
        Ok(())
    }
}
