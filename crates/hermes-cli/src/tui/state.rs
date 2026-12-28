//! TUI model and the `hermes-gateway-v1` event reducer. Pure: no I/O, no terminal.

use serde_json::Value;

/// One transcript row.
#[derive(Debug, Clone, PartialEq)]
pub enum Entry {
    User(String),
    Assistant {
        text: String,
        streaming: bool,
    },
    Reasoning {
        text: String,
        streaming: bool,
    },
    Tool(Tool),
    /// Notices, slash output, side-agent results.
    System(String),
    Error(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolState {
    #[default]
    Running,
    Done,
    Failed,
}

/// A tool panel (`tool.start` → `tool.progress` → `tool.complete`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Tool {
    pub id: String,
    pub name: String,
    pub preview: String,
    pub state: ToolState,
    pub duration_s: Option<f64>,
    pub summary: Option<String>,
    pub progress: Option<String>,
}

/// Approval choices in upstream display order (`prompts.tsx::APPROVAL_OPTS`).
pub const APPROVAL_OPTS: [&str; 4] = ["once", "session", "always", "deny"];

/// A pending `approval.request`.
#[derive(Debug, Clone, PartialEq)]
pub struct Approval {
    pub prompt_id: String,
    pub command: String,
    pub description: String,
    /// `approvalRows`: the gateway's choices in display order, plus `tell` when `deny` is one.
    pub rows: Vec<&'static str>,
    pub selected: usize,
    pub page: usize,
    /// `Some` while typing the "tell Hermes what to do instead" instruction.
    pub telling: Option<String>,
}

/// A pending `clarify.request` (one question per prompt id).
#[derive(Debug, Clone, PartialEq)]
pub struct Clarify {
    pub prompt_id: String,
    pub question: String,
    pub choices: Vec<String>,
    pub multi: bool,
    /// Cursor over `choices` + the trailing "Other" row.
    pub selected: usize,
    /// `Some` while typing a free-text answer.
    pub typing: Option<String>,
    pub picked: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Prompt {
    Approval(Approval),
    Clarify(Clarify),
}

impl Prompt {
    pub fn id(&self) -> &str {
        match self {
            Prompt::Approval(a) => &a.prompt_id,
            Prompt::Clarify(c) => &c.prompt_id,
        }
    }
}

/// One row of the session switcher.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionRow {
    pub id: String,
    pub title: String,
    pub source: String,
    pub message_count: i64,
    pub running: bool,
    pub preview: String,
}

/// Session switcher overlay (Ctrl+X, bare `/resume`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Sessions {
    pub rows: Vec<SessionRow>,
    pub query: String,
    pub selected: usize,
}

impl Sessions {
    /// Rows matching the typed filter (title, id or preview, case-insensitive).
    pub fn visible(&self) -> Vec<&SessionRow> {
        let q = self.query.to_lowercase();
        self.rows
            .iter()
            .filter(|r| {
                q.is_empty()
                    || r.title.to_lowercase().contains(&q)
                    || r.id.contains(&q)
                    || r.preview.to_lowercase().contains(&q)
            })
            .collect()
    }
}

/// A delegated subagent (`subagent.*`), shown in the agents dock.
#[derive(Debug, Clone, PartialEq)]
pub struct Subagent {
    pub id: String,
    pub goal: String,
    pub status: String,
    pub last: String,
}

/// Token/context counters for the status bar.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Usage {
    pub total: u64,
    pub context_used: u64,
    pub context_max: u64,
    pub cost_usd: Option<f64>,
    pub compressions: u64,
}

impl Usage {
    /// Context fill in percent (None without a known window).
    pub fn context_percent(&self) -> Option<u64> {
        (self.context_max > 0).then(|| (self.context_used * 100 / self.context_max).min(100))
    }

    fn merge(&mut self, p: &Value) {
        let n = |k: &str| p.get(k).and_then(Value::as_u64);
        if let Some(t) =
            n("total_tokens").or_else(|| Some(n("input_tokens")? + n("output_tokens").unwrap_or(0)))
        {
            self.total = t;
        }
        if let Some(c) = n("context_tokens").or_else(|| n("last_prompt_tokens")) {
            self.context_used = c;
        }
        if let Some(c) = n("context_length") {
            self.context_max = c;
        }
        if let Some(c) = p.get("cost_usd").and_then(Value::as_f64) {
            self.cost_usd = Some(c);
        }
        if let Some(c) = n("compression_count") {
            self.compressions = c;
        }
    }
}

/// Everything the TUI shows.
#[derive(Debug, Default)]
pub struct App {
    pub entries: Vec<Entry>,
    /// Live session id (gateway handle).
    pub session_id: Option<String>,
    pub stored_id: String,
    pub title: String,
    pub model: String,
    pub provider: String,
    pub cwd: String,
    pub running: bool,
    pub execution_generation: i64,
    pub replay_epoch: String,
    pub last_seq: u64,
    /// Set by `session.replay_gap`; the loop re-attaches.
    pub needs_resync: bool,
    pub usage: Usage,
    /// Live `status.update` / `tool.generating` text while busy.
    pub status: String,
    pub prompts: Vec<Prompt>,
    pub sessions: Option<Sessions>,
    pub todos: Vec<Value>,
    pub subagents: Vec<Subagent>,
    pub show_dock: bool,
    pub show_reasoning: bool,
    pub reasoning_full: bool,
    /// Lines scrolled up from the bottom of the transcript.
    pub scroll: usize,
    /// Largest useful `scroll`, recorded by the last draw.
    pub max_scroll: std::cell::Cell<usize>,
    /// Assistant text was streamed during the current turn.
    turn_streamed: bool,
    turn_reasoned: bool,
}

impl App {
    /// `show_reasoning` / `reasoning_full` come from `display.*`.
    pub fn new(show_reasoning: bool, reasoning_full: bool) -> Self {
        App {
            show_reasoning,
            reasoning_full,
            show_dock: true,
            ..Default::default()
        }
    }

    /// Transcript notice.
    pub fn system(&mut self, text: impl Into<String>) {
        self.close_streams();
        self.entries.push(Entry::System(text.into()));
        self.scroll = 0;
    }

    pub fn error(&mut self, text: impl Into<String>) {
        self.close_streams();
        self.entries.push(Entry::Error(text.into()));
        self.scroll = 0;
    }

    /// A user prompt echo.
    pub fn user(&mut self, text: impl Into<String>) {
        self.close_streams();
        self.entries.push(Entry::User(text.into()));
        self.scroll = 0;
    }

    /// Load a `session.create` / `session.resume` snapshot (`SessionCreateResult`).
    pub fn load_snapshot(&mut self, snap: &Value) {
        let s = |k: &str| {
            snap.get(k)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        self.entries.clear();
        self.prompts.clear();
        self.todos.clear();
        self.subagents.clear();
        self.usage = Usage::default();
        self.status.clear();
        self.scroll = 0;
        self.turn_streamed = false;
        self.turn_reasoned = false;
        self.needs_resync = false;
        self.session_id = Some(s("session_id")).filter(|x| !x.is_empty());
        self.stored_id = s("stored_session_id");
        self.replay_epoch = s("replay_epoch");
        self.last_seq = snap
            .get("last_sequence")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        self.execution_generation = snap
            .get("execution_generation")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        self.running = snap.get("running").and_then(Value::as_bool) == Some(true);
        if let Some(info) = snap.get("info") {
            self.apply_info(info);
        }
        for m in snap
            .get("messages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            self.push_transcript(m);
        }
        for p in snap
            .get("prompts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            self.push_prompt(p);
        }
    }

    fn apply_info(&mut self, info: &Value) {
        let set = |dst: &mut String, k: &str| {
            if let Some(v) = info.get(k).and_then(Value::as_str) {
                *dst = v.to_string();
            }
        };
        set(&mut self.model, "model");
        set(&mut self.provider, "provider");
        set(&mut self.title, "title");
        set(&mut self.cwd, "cwd");
        if let Some(r) = info.get("running").and_then(Value::as_bool) {
            self.running = r;
        }
    }

    /// One `TranscriptMessage` from a snapshot.
    fn push_transcript(&mut self, m: &Value) {
        let text = m.get("text").and_then(Value::as_str).unwrap_or("");
        match m.get("role").and_then(Value::as_str).unwrap_or("") {
            "user" => self.entries.push(Entry::User(text.into())),
            "assistant" => {
                if let Some(r) = m.get("reasoning").and_then(Value::as_str)
                    && !r.trim().is_empty()
                {
                    self.entries.push(Entry::Reasoning {
                        text: r.into(),
                        streaming: false,
                    });
                }
                if !text.trim().is_empty() {
                    self.entries.push(Entry::Assistant {
                        text: text.into(),
                        streaming: false,
                    });
                }
                for tc in m
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let f = &tc["function"];
                    self.entries.push(Entry::Tool(Tool {
                        id: tc["id"].as_str().unwrap_or("").into(),
                        name: f["name"].as_str().unwrap_or("tool").into(),
                        state: ToolState::Done,
                        ..Default::default()
                    }));
                }
            }
            "system" if !text.is_empty() => self.entries.push(Entry::System(text.into())),
            _ => {}
        }
    }

    fn push_prompt(&mut self, p: &Value) {
        let id = p
            .get("prompt_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if id.is_empty() || self.prompts.iter().any(|x| x.id() == id) {
            return;
        }
        let strs = |k: &str| -> Vec<String> {
            p.get(k)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        };
        let text = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let prompt = if p.get("kind").and_then(Value::as_str) == Some("clarify") {
            Prompt::Clarify(Clarify {
                prompt_id: id,
                question: text("question"),
                choices: strs("choices"),
                multi: p.get("multi_select").and_then(Value::as_bool) == Some(true),
                selected: 0,
                typing: None,
                picked: Vec::new(),
            })
        } else {
            let choices = strs("choices");
            let mut rows: Vec<&'static str> = if choices.is_empty() {
                APPROVAL_OPTS.to_vec()
            } else {
                APPROVAL_OPTS
                    .into_iter()
                    .filter(|o| choices.iter().any(|c| c == o))
                    .collect()
            };
            if rows.contains(&"deny") {
                rows.push("tell");
            }
            Prompt::Approval(Approval {
                prompt_id: id,
                command: text("command"),
                description: text("description"),
                rows,
                selected: 0,
                page: 0,
                telling: None,
            })
        };
        self.close_streams();
        self.prompts.push(prompt);
    }

    /// Remove a settled/cancelled prompt.
    pub fn settle_prompt(&mut self, id: &str) {
        self.prompts.retain(|p| p.id() != id);
    }

    /// Finish open streaming rows (segment boundary, tool start, prompt).
    fn close_streams(&mut self) {
        for e in self.entries.iter_mut().rev().take(4) {
            match e {
                Entry::Assistant { streaming, .. } | Entry::Reasoning { streaming, .. } => {
                    *streaming = false
                }
                _ => {}
            }
        }
    }

    fn append_stream(&mut self, reasoning: bool, chunk: &str) {
        let open = self.entries.last_mut().and_then(|e| match (e, reasoning) {
            (
                Entry::Assistant {
                    text,
                    streaming: true,
                },
                false,
            )
            | (
                Entry::Reasoning {
                    text,
                    streaming: true,
                },
                true,
            ) => Some(text),
            _ => None,
        });
        match open {
            Some(t) => t.push_str(chunk),
            None => {
                self.close_streams();
                let text = chunk.to_string();
                self.entries.push(if reasoning {
                    Entry::Reasoning {
                        text,
                        streaming: true,
                    }
                } else {
                    Entry::Assistant {
                        text,
                        streaming: true,
                    }
                });
            }
        }
    }

    fn tool_mut(&mut self, id: &str) -> Option<&mut Tool> {
        self.entries.iter_mut().rev().find_map(|e| match e {
            Entry::Tool(t) if t.id == id => Some(t),
            _ => None,
        })
    }

    /// Apply one event frame (`params` of a `method: "event"` notification:
    /// `{type, session_id, payload, seq, replay_epoch, execution_generation?}`).
    pub fn apply(&mut self, frame: &Value) {
        let ty = frame.get("type").and_then(Value::as_str).unwrap_or("");
        if let (Some(mine), Some(sid)) = (
            self.session_id.as_deref(),
            frame.get("session_id").and_then(Value::as_str),
        ) && mine != sid
        {
            return;
        }
        if let Some(seq) = frame.get("seq").and_then(Value::as_u64) {
            let epoch = frame
                .get("replay_epoch")
                .and_then(Value::as_str)
                .unwrap_or("");
            if epoch == self.replay_epoch && seq <= self.last_seq {
                return; // already applied (replay overlap)
            }
            if !epoch.is_empty() {
                self.replay_epoch = epoch.to_string();
            }
            self.last_seq = seq;
        }
        if let Some(g) = frame.get("execution_generation").and_then(Value::as_i64) {
            self.execution_generation = g;
        }
        let empty = Value::Null;
        let p = frame.get("payload").unwrap_or(&empty);
        let text = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        if !matches!(ty, "session.usage" | "session.info" | "session.title") {
            self.scroll = 0;
        }
        match ty {
            "session.info" => {
                let was = self.running;
                self.apply_info(p);
                if self.running && !was {
                    self.turn_streamed = false;
                    self.turn_reasoned = false;
                    self.status.clear();
                }
                if !self.running {
                    self.status.clear();
                    self.close_streams();
                    for t in self.entries.iter_mut().filter_map(|e| match e {
                        Entry::Tool(t) if t.state == ToolState::Running => Some(t),
                        _ => None,
                    }) {
                        t.state = ToolState::Failed;
                    }
                }
            }
            "message.start" => {
                self.close_streams();
            }
            "message.delta" => match p.get("text").and_then(Value::as_str) {
                Some(t) if !t.is_empty() => {
                    self.turn_streamed = true;
                    self.append_stream(false, t);
                }
                Some(_) => {}
                None => self.close_streams(),
            },
            "message.interim" => {
                let t = text("text");
                if p.get("already_streamed").and_then(Value::as_bool) != Some(true)
                    && !t.trim().is_empty()
                {
                    self.close_streams();
                    self.entries.push(Entry::Assistant {
                        text: t,
                        streaming: false,
                    });
                    self.turn_streamed = true;
                }
            }
            "reasoning.delta" | "thinking.delta" => {
                let t = text("text");
                if !t.is_empty() {
                    self.turn_reasoned = true;
                    self.append_stream(true, &t);
                }
            }
            "reasoning.available" => {
                let t = text("text");
                if !self.turn_reasoned && !t.trim().is_empty() {
                    self.turn_reasoned = true;
                    self.close_streams();
                    self.entries.push(Entry::Reasoning {
                        text: t,
                        streaming: false,
                    });
                }
            }
            "message.complete" => {
                self.close_streams();
                if let Some(u) = p.get("usage") {
                    self.usage.merge(u);
                }
                let t = text("text");
                if !self.turn_reasoned
                    && let Some(r) = p.get("reasoning").and_then(Value::as_str)
                    && !r.trim().is_empty()
                {
                    self.entries.push(Entry::Reasoning {
                        text: r.into(),
                        streaming: false,
                    });
                }
                if !self.turn_streamed && !t.trim().is_empty() {
                    self.entries.push(Entry::Assistant {
                        text: t,
                        streaming: false,
                    });
                }
                match p.get("status").and_then(Value::as_str) {
                    Some("error") => {
                        let e = text("error");
                        self.entries.push(Entry::Error(if e.is_empty() {
                            "error".into()
                        } else {
                            e
                        }));
                    }
                    Some("interrupted") => self.entries.push(Entry::System("interrupted".into())),
                    _ => {}
                }
                self.turn_streamed = false;
                self.turn_reasoned = false;
                self.status.clear();
            }
            "tool.start" => {
                self.close_streams();
                let preview = p
                    .get("preview")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| p.get("context").and_then(Value::as_str).map(str::to_string))
                    .unwrap_or_else(|| args_preview(p.get("args")));
                self.entries.push(Entry::Tool(Tool {
                    id: text("tool_id"),
                    name: text("name"),
                    preview,
                    ..Default::default()
                }));
                self.status.clear();
            }
            "tool.generating" => self.status = format!("preparing {}…", text("name")),
            "tool.progress" => {
                let id = text("tool_id");
                let line = progress_line(p);
                if let Some(t) = self.tool_mut(&id) {
                    t.progress = Some(line);
                }
            }
            "tool.complete" => {
                let id = text("tool_id");
                let state = if tool_failed(p.get("result")) {
                    ToolState::Failed
                } else {
                    ToolState::Done
                };
                let summary = p
                    .get("summary")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let duration = p.get("duration_s").and_then(Value::as_f64);
                match self.tool_mut(&id) {
                    Some(t) => {
                        t.state = state;
                        t.duration_s = duration;
                        t.summary = summary;
                        t.progress = None;
                    }
                    None => self.entries.push(Entry::Tool(Tool {
                        id,
                        name: text("name"),
                        state,
                        duration_s: duration,
                        summary,
                        ..Default::default()
                    })),
                }
                if let Some(t) = p.get("todos").and_then(Value::as_array) {
                    self.todos = t.clone();
                }
            }
            "tool.output_risk" => self.entries.push(Entry::System(format!(
                "⚠ {} output flagged ({}){}",
                text("name"),
                text("risk"),
                if p.get("redacted").and_then(Value::as_bool) == Some(true) {
                    " · redacted"
                } else {
                    ""
                }
            ))),
            "todo.updated" => {
                self.todos = p
                    .get("todos")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
            }
            "status.update" => self.status = text("text"),
            "notice" => self.system(text("message")),
            "agent.print" | "review.summary" => self.system(text("text")),
            "notification.show" => {
                let detail = text("detail");
                self.system(if detail.is_empty() {
                    text("text")
                } else {
                    detail
                });
            }
            "background.complete" | "btw.complete" => {
                let q = text("question");
                let head = if q.is_empty() {
                    format!("[{}]", text("task_id"))
                } else {
                    format!("[btw] {q}")
                };
                self.system(format!("{head}\n{}", text("text")));
            }
            "error" => self.error(text("message")),
            "session.usage" => self.usage.merge(p),
            "session.title" => self.title = text("title"),
            "approval.request" | "clarify.request" => self.push_prompt(p),
            "approval.settled" | "clarify.settled" => self.settle_prompt(&text("prompt_id")),
            "approval.cancelled" => {
                let ids = p.get("request_ids").and_then(Value::as_array);
                let cancelled = |id: &str| ids.is_some_and(|ids| ids.iter().any(|v| v == id));
                self.prompts
                    .retain(|x| !matches!(x, Prompt::Approval(a) if cancelled(&a.prompt_id)));
            }
            "session.replay_gap" => self.needs_resync = true,
            t if t.starts_with("subagent.") => self.apply_subagent(t, p),
            _ => {}
        }
    }

    fn apply_subagent(&mut self, ty: &str, p: &Value) {
        let s = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let id = Some(s("subagent_id"))
            .filter(|x| !x.is_empty())
            .unwrap_or_else(|| format!("{}:{}", s("goal"), p["task_index"]));
        let idx = match self.subagents.iter().position(|a| a.id == id) {
            Some(i) => i,
            None => {
                self.subagents.push(Subagent {
                    id: id.clone(),
                    goal: s("goal"),
                    status: "running".into(),
                    last: String::new(),
                });
                self.subagents.len() - 1
            }
        };
        let a = &mut self.subagents[idx];
        match ty {
            "subagent.tool" => a.last = s("tool_name"),
            "subagent.thinking" => a.last = s("text"),
            "subagent.complete" => {
                a.status = Some(s("status"))
                    .filter(|x| !x.is_empty())
                    .unwrap_or_else(|| "completed".into());
                let summary = s("summary");
                if !summary.is_empty() {
                    a.last = summary;
                }
            }
            _ => {}
        }
    }

    /// Subagents still running (the dock hides when none are).
    pub fn active_subagents(&self) -> impl Iterator<Item = &Subagent> {
        self.subagents.iter().filter(|a| a.status == "running")
    }
}

/// `{"error": …}` / `{"success": false}` results mark the panel failed.
fn tool_failed(result: Option<&Value>) -> bool {
    let parsed;
    let v = match result {
        Some(Value::String(s)) => {
            parsed = serde_json::from_str::<Value>(s).unwrap_or_default();
            &parsed
        }
        Some(v) => v,
        None => return false,
    };
    v.get("success") == Some(&Value::Bool(false))
        || v.get("error").is_some_and(|e| !e.is_null() && e != "")
}

/// `tool.progress` → `message (percent%)` / `progress/total`.
fn progress_line(p: &Value) -> String {
    let msg = p.get("message").and_then(Value::as_str).unwrap_or("");
    let pct = p.get("percent").and_then(Value::as_i64).or_else(|| {
        let total = p.get("total").and_then(Value::as_f64)?;
        let prog = p.get("progress").and_then(Value::as_f64)?;
        (total > 0.0).then_some((prog / total * 100.0) as i64)
    });
    match (msg.is_empty(), pct) {
        (false, Some(n)) => format!("{msg} ({n}%)"),
        (false, None) => msg.to_string(),
        (true, Some(n)) => format!("{n}%"),
        (true, None) => p
            .get("progress")
            .and_then(Value::as_f64)
            .map(|x| x.to_string())
            .unwrap_or_default(),
    }
}

/// First string argument, for tools that send no `preview`.
fn args_preview(args: Option<&Value>) -> String {
    let Some(Value::Object(m)) = args else {
        return String::new();
    };
    m.values()
        .find_map(Value::as_str)
        .map(|s| s.lines().next().unwrap_or("").to_string())
        .unwrap_or_default()
}
