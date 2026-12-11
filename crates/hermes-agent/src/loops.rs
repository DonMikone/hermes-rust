//! Recurring in-session wakeups — the `/loop` command (upstream `hermes_cli/loops.py`,
//! `session_rules/automation.py::LoopState`). A loop stops when a wakeup reply ends with
//! `LOOP_COMPLETE` on its own line, after `--times N` ticks, when the `--until` judge rules the
//! condition met, or when the `loops.max_ticks` backstop pauses it. State lives in `state.db`
//! `state_meta` under `loop:<session_id>`; tick claims are compare-and-set writes.

use crate::goals::{GoalEnv, GoalManager, JudgeFn, judge_goal, plural};
use hermes_core::Config;
use hermes_state::{Store, now};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::sync::{Arc, LazyLock};

pub const DEFAULT_MIN_INTERVAL_SECONDS: i64 = 30;
pub const DEFAULT_MAX_TICKS: i64 = 100;
pub const DEFAULT_SELF_PACED_FLOOR_SECONDS: i64 = 60;
pub const DEFAULT_SELF_PACED_CEILING_SECONDS: i64 = 15 * 60;
pub const LOOP_COMPLETE_MARKER: &str = "LOOP_COMPLETE";
const META_PREFIX: &str = "loop:";

pub const WAKEUP_PROMPT_TEMPLATE: &str = "[/loop wakeup #{tick}{cadence}]\nRecurring task: {prompt}\n\nThis is an automatic wakeup from the /loop the user set. Perform the task now against the CURRENT state (re-check files, processes, or services fresh — do not assume anything from earlier iterations still holds). Report concisely what you found or did this iteration.\nIf the task is now complete, no longer applicable, or the thing you were watching has finished, say so and end your reply with LOOP_COMPLETE on its own line — that stops the loop.";

pub const WAKEUP_PROMPT_WITH_UNTIL_TEMPLATE: &str = "[/loop wakeup #{tick}{cadence}]\nRecurring task: {prompt}\n\nStop condition: {until}\n\nThis is an automatic wakeup from the /loop the user set. Perform the task now against the CURRENT state (re-check files, processes, or services fresh — do not assume anything from earlier iterations still holds). Report concisely what you found or did this iteration, and show concrete evidence of the stop condition's status.\nIf the stop condition is met, or the task is no longer applicable, say so and end your reply with LOOP_COMPLETE on its own line — that stops the loop.";

pub const LOOP_HELP: &str = "Usage: /loop [interval] <prompt> [--times N] [--forever] [--later] [--until <condition>]\n  /loop 5m check the deploy status      — first run now, then every 5m\n  /loop every 10m /recap                — loop a slash command\n  /loop keep fixing tests until green   — self-paced (backs off while output is unchanged)\n  /loop 2m poll CI --times 30           — stop after 30 runs (default cap: 100)\n  /loop 10m check CI --later --forever  — first run in 10m, no run limit\n  /loop 5m watch the queue --until queue is empty\n  /loop every 1.5h summarize the inbox  — 1.5h / 90min / 1d spellings work too\nControls: /loop status · /loop pause · /loop resume · /loop stop (or off)\nThe loop also stops itself when the agent replies with LOOP_COMPLETE.";

static LOOP_COMPLETE_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(?im)^\s*LOOP_COMPLETE\s*[.!]?\s*$").unwrap());
static INTERVAL_TOKEN_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(?i)^(?:(\d+)h)?(?:(\d+)m)?(?:(\d+)s)?$").unwrap());
static HEARTBEAT_INTERVAL_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?i)^\s*(?:every\s+)?(\d+(?:\.\d+)?)\s*(s|sec|secs|seconds?|m|min|mins|minutes?|h|hr|hrs|hours?|d|days?)\s*$").unwrap()
});

/// `heartbeat.interval_seconds`: `10m` / `1.5h` / `every 90 minutes`.
pub fn heartbeat_interval_seconds(text: &str) -> Option<i64> {
    let c = HEARTBEAT_INTERVAL_RE.captures(text)?;
    let n: f64 = c[1].parse().ok()?;
    let unit = match c[2].to_lowercase().chars().next()? {
        's' => 1.0,
        'm' => 60.0,
        'h' => 3600.0,
        _ => 86400.0,
    };
    Some((n * unit) as i64)
}

/// `parse_interval_token`: total seconds for `30s`/`5m`/`2h`/`1h30m` (or a heartbeat spelling).
/// A bare number is not an interval.
pub fn parse_interval_token(token: &str) -> Option<i64> {
    let t = token.trim();
    let total = match INTERVAL_TOKEN_RE.captures(t) {
        Some(c)
            if t.starts_with(|ch: char| ch.is_ascii_digit())
                && !t.chars().all(|ch| ch.is_ascii_digit()) =>
        {
            let g = |i| {
                c.get(i)
                    .and_then(|m| m.as_str().parse::<i64>().ok())
                    .unwrap_or(0)
            };
            g(1) * 3600 + g(2) * 60 + g(3)
        }
        _ if !t.is_empty() && !t.chars().any(char::is_whitespace) => heartbeat_interval_seconds(t)?,
        _ => return None,
    };
    (total > 0).then_some(total)
}

/// Parsed `/loop` arguments (`parse_loop_args`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LoopArgs {
    pub interval_seconds: Option<i64>,
    pub prompt: String,
    pub times: i64,
    pub until: String,
    pub forever: bool,
    pub later: bool,
    pub error: Option<String>,
}

/// `parse_loop_args`: `/loop [interval] <prompt> [--times N] [--until ...] [--forever] [--later]`.
pub fn parse_loop_args(text: &str) -> LoopArgs {
    let mut r = LoopArgs::default();
    let mut raw = text.trim().to_string();
    if raw.is_empty() {
        r.error = Some("empty".into());
        return r;
    }
    let mut strip = |flag: &str| {
        let re =
            fancy_regex::Regex::new(&format!(r"(?:^|\s)--{flag}(?=\s|$)")).expect("flag regex");
        let stripped = re.replace_all(&raw, " ").trim().to_string();
        let hit = stripped != raw;
        raw = stripped;
        hit
    };
    r.forever = strip("forever");
    r.later = strip("later");
    static TIMES: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\s--times\s+(\S+)").unwrap());
    static UNTIL: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?s)\s--until\s+(.+)$").unwrap());
    if let Some(c) = TIMES.captures(&raw) {
        let val = c[1].to_string();
        match val.parse::<i64>() {
            Ok(n) if n >= 1 => r.times = n,
            _ => {
                r.error = Some(format!(
                    "--times expects a positive integer, got {}",
                    hermes_core::yaml11::py_repr(&Value::String(val))
                ));
                return r;
            }
        }
        let m = c.get(0).expect("match");
        raw = format!("{}{}", &raw[..m.start()], &raw[m.end()..])
            .trim()
            .to_string();
    }
    if let Some(c) = UNTIL.captures(&raw) {
        r.until = c[1].trim().to_string();
        raw = raw[..c.get(0).expect("match").start()].trim().to_string();
    }
    let mut tokens: Vec<String> = raw
        .splitn(2, char::is_whitespace)
        .map(str::to_owned)
        .collect();
    if tokens.len() > 1 && tokens[0].eq_ignore_ascii_case("every") {
        raw = tokens[1].trim_start().to_string();
        tokens = raw
            .splitn(2, char::is_whitespace)
            .map(str::to_owned)
            .collect();
    }
    let interval = tokens.first().and_then(|t| parse_interval_token(t));
    if interval.is_some() {
        raw = tokens
            .get(1)
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
    }
    if raw.is_empty() {
        r.error = Some("missing prompt (usage: /loop [interval] <prompt>)".into());
        return r;
    }
    r.interval_seconds = interval;
    r.prompt = raw;
    r
}

/// `format_interval`: `90` → `1m30s`.
pub fn format_interval(seconds: f64) -> String {
    let total = seconds.round().max(0.0) as i64;
    let (h, rem) = (total / 3600, total % 3600);
    let (m, s) = (rem / 60, rem % 60);
    let mut out = String::new();
    if h > 0 {
        out += &format!("{h}h");
    }
    if m > 0 {
        out += &format!("{m}m");
    }
    if s > 0 || out.is_empty() {
        out += &format!("{s}s");
    }
    out
}

/// The `loops.*` knobs.
#[derive(Clone, Copy, Debug)]
pub struct LoopConfig {
    pub min_interval_seconds: i64,
    pub max_ticks: i64,
    pub self_paced_floor_seconds: i64,
    pub self_paced_ceiling_seconds: i64,
}

impl LoopConfig {
    pub fn from_config(config: &Config) -> Self {
        let get = |k: &str, d: i64, floor: i64| match config.get(&format!("loops.{k}")) {
            Some(Value::Number(n)) => n.as_i64().map_or(d, |v| v.max(floor)),
            Some(Value::String(s)) => s.trim().parse::<i64>().map_or(d, |v| v.max(floor)),
            _ => d.max(floor),
        };
        let floor = get(
            "self_paced_floor_seconds",
            DEFAULT_SELF_PACED_FLOOR_SECONDS,
            10,
        );
        LoopConfig {
            min_interval_seconds: get("min_interval_seconds", DEFAULT_MIN_INTERVAL_SECONDS, 5),
            max_ticks: get("max_ticks", DEFAULT_MAX_TICKS, 0),
            self_paced_floor_seconds: floor,
            self_paced_ceiling_seconds: get(
                "self_paced_ceiling_seconds",
                floor.max(DEFAULT_SELF_PACED_CEILING_SECONDS),
                floor,
            ),
        }
    }
}

/// Serializable `/loop` state (`LoopState`).
#[derive(Clone, Debug, PartialEq)]
pub struct LoopState {
    pub prompt: String,
    pub status: String,
    pub mode: String,
    pub interval_seconds: f64,
    pub current_delay: f64,
    pub times: i64,
    pub until: String,
    pub max_ticks: i64,
    pub ticks_fired: i64,
    pub created_at: f64,
    pub last_fired_at: f64,
    pub next_due_at: f64,
    pub awaiting_response: bool,
    pub last_response_digest: String,
    pub paused_reason: Option<String>,
    pub last_stop_reason: Option<String>,
    pub route: Map<String, Value>,
    pub queued_turn: String,
    pub quiet: bool,
}

impl LoopState {
    pub fn to_json(&self) -> String {
        let v = json!({
            "prompt": self.prompt, "status": self.status, "mode": self.mode,
            "interval_seconds": self.interval_seconds, "current_delay": self.current_delay,
            "times": self.times, "until": self.until, "max_ticks": self.max_ticks,
            "ticks_fired": self.ticks_fired, "created_at": self.created_at,
            "last_fired_at": self.last_fired_at, "next_due_at": self.next_due_at,
            "awaiting_response": self.awaiting_response,
            "last_response_digest": self.last_response_digest,
            "paused_reason": self.paused_reason, "last_stop_reason": self.last_stop_reason,
            "route": self.route, "queued_turn": self.queued_turn, "quiet": self.quiet,
        });
        hermes_state::pyfmt::json_dumps(&v, false)
    }

    pub fn from_json(raw: &str) -> Option<Self> {
        let d: Map<String, Value> = serde_json::from_str(raw).ok()?;
        let s = |k: &str| d.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let f = |k: &str, def: f64| d.get(k).map_or(def, |v| v.as_f64().unwrap_or(0.0));
        let i = |k: &str, def: i64| d.get(k).map_or(def, |v| v.as_f64().map_or(0, |x| x as i64));
        let b = |k: &str| d.get(k).is_some_and(hermes_core::config::truthy);
        Some(LoopState {
            prompt: s("prompt"),
            status: d
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("active")
                .into(),
            mode: d
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("interval")
                .into(),
            interval_seconds: f("interval_seconds", 0.0),
            current_delay: f("current_delay", 0.0),
            times: i("times", 0),
            until: s("until"),
            max_ticks: i("max_ticks", DEFAULT_MAX_TICKS),
            ticks_fired: i("ticks_fired", 0),
            created_at: f("created_at", 0.0),
            last_fired_at: f("last_fired_at", 0.0),
            next_due_at: f("next_due_at", 0.0),
            awaiting_response: b("awaiting_response"),
            last_response_digest: s("last_response_digest"),
            paused_reason: d
                .get("paused_reason")
                .and_then(Value::as_str)
                .map(str::to_owned),
            last_stop_reason: d
                .get("last_stop_reason")
                .and_then(Value::as_str)
                .map(str::to_owned),
            route: d
                .get("route")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
            queued_turn: s("queued_turn"),
            quiet: b("quiet"),
        })
    }

    fn cadence_label(&self) -> String {
        if self.mode == "self_paced" {
            let live = if self.current_delay != 0.0 {
                format!(", currently {}", format_interval(self.current_delay))
            } else {
                String::new()
            };
            return format!("self-paced{live}");
        }
        format!("every {}", format_interval(self.interval_seconds))
    }

    /// The next wait: the live delay, else the interval, else the self-paced floor.
    fn base_delay(&self, floor: f64) -> f64 {
        [self.current_delay, self.interval_seconds, floor]
            .into_iter()
            .find(|d| *d != 0.0)
            .unwrap_or(floor)
    }

    fn remaining_label(&self) -> String {
        if self.status != "active" {
            return String::new();
        }
        let r = self.next_due_at - now();
        if r <= 0.0 {
            "due now".into()
        } else {
            format!("next in {}", format_interval(r))
        }
    }
}

/// `response_signals_complete`.
pub fn response_signals_complete(response: &str) -> bool {
    !response.is_empty() && LOOP_COMPLETE_RE.is_match(response)
}

/// `_digest_response`: clock/date/duration-insensitive digest for self-paced backoff.
fn digest_response(response: &str) -> String {
    static CLOCK: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\d{1,2}:\d{2}(:\d{2})?").unwrap());
    static DATE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\d{4}-\d{2}-\d{2}").unwrap());
    static DUR: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"\b\d+(\.\d+)?\s*(s|sec|secs|seconds|m|min|mins|minutes|h|hr|hrs|hours)\b",
        )
        .unwrap()
    });
    static WS: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\s+").unwrap());
    let t = response.trim().to_lowercase();
    let t = CLOCK.replace_all(&t, "");
    let t = DATE.replace_all(&t, "");
    let t = DUR.replace_all(&t, "");
    let t = WS.replace_all(&t, " ");
    hermes_tools::files::tracking::hex(&Sha256::digest(t.as_bytes()))
}

fn dash(r: &Option<String>) -> String {
    r.as_deref()
        .filter(|r| !r.is_empty())
        .map(|r| format!(" — {r}"))
        .unwrap_or_default()
}

/// The result of `complete_tick` / a stop.
#[derive(Clone, Debug, PartialEq)]
pub struct TickOutcome {
    pub status: Option<String>,
    pub stopped: bool,
    pub reason: String,
    pub message: String,
}

/// Per-session `/loop` state + tick decisions (`LoopManager`).
pub struct LoopManager {
    store: Arc<Store>,
    pub session_id: String,
    cfg: LoopConfig,
    state: Option<LoopState>,
    raw: Option<String>,
}

fn meta_key(sid: &str) -> String {
    format!("{META_PREFIX}{sid}")
}

fn load_raw(store: &Store, sid: &str) -> (Option<LoopState>, Option<String>) {
    if sid.is_empty() {
        return (None, None);
    }
    let raw = store.get_meta(&meta_key(sid)).ok().flatten();
    (raw.as_deref().and_then(LoopState::from_json), raw)
}

/// `migrate_loop_to_session`: carry a loop across a compression rotation.
pub fn migrate_loop_to_session(store: &Store, old: &str, new: &str) -> bool {
    if old.is_empty() || new.is_empty() || old == new {
        return false;
    }
    let (Some(mut st), _) = load_raw(store, old) else {
        return false;
    };
    if st.status == "cleared" || load_raw(store, new).0.is_some() {
        return false;
    }
    let _ = store.set_meta(&meta_key(new), &st.to_json());
    st.status = "cleared".into();
    let _ = store.set_meta(&meta_key(old), &st.to_json());
    true
}

impl LoopManager {
    pub fn new(store: Arc<Store>, session_id: &str, cfg: LoopConfig) -> Self {
        let (state, raw) = load_raw(&store, session_id);
        LoopManager {
            store,
            session_id: session_id.into(),
            cfg,
            state,
            raw,
        }
    }

    pub fn state(&self) -> Option<&LoopState> {
        self.state.as_ref()
    }
    pub fn refresh(&mut self) {
        (self.state, self.raw) = load_raw(&self.store, &self.session_id);
    }
    pub fn is_active(&self) -> bool {
        self.state.as_ref().is_some_and(|s| s.status == "active")
    }
    pub fn has_loop(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|s| s.status == "active" || s.status == "paused")
    }

    fn save(&mut self) {
        if let Some(s) = &self.state {
            let j = s.to_json();
            let _ = self.store.set_meta(&meta_key(&self.session_id), &j);
            self.raw = Some(j);
        }
    }

    /// `_save_claimed`: compare-and-set against the row this manager read.
    fn save_claimed(&mut self) -> bool {
        let (Some(s), Some(old)) = (&self.state, &self.raw) else {
            return false;
        };
        let new = s.to_json();
        if self
            .store
            .replace_meta(&meta_key(&self.session_id), old, &new)
            .unwrap_or(false)
        {
            self.raw = Some(new);
            return true;
        }
        self.refresh();
        false
    }

    /// `status_line`.
    pub fn status_line(&self) -> String {
        let Some(s) = self.state.as_ref().filter(|s| s.status != "cleared") else {
            return "No loop set. Start one with /loop [interval] <prompt>.".into();
        };
        let fired = plural(s.ticks_fired as usize, "tick");
        let mut caps = if s.times != 0 {
            vec![format!("{}/{} runs", s.ticks_fired, s.times)]
        } else if s.max_ticks != 0 {
            vec![format!("{}/{} budget", s.ticks_fired, s.max_ticks)]
        } else if s.ticks_fired != 0 {
            vec!["no limit".to_string(), fired.clone()]
        } else {
            vec!["no limit".to_string()]
        };
        if !s.until.is_empty() {
            caps.push(format!("until: {}", s.until));
        }
        let meta = format!("{}, {}", s.cadence_label(), caps.join(", "));
        match s.status.as_str() {
            "active" => {
                let remaining = s.remaining_label();
                let tail = if s.awaiting_response {
                    ", wakeup running".to_string()
                } else if !remaining.is_empty() {
                    format!(", {remaining}")
                } else {
                    String::new()
                };
                format!("↻ Loop (active, {meta}{tail}): {}", s.prompt)
            }
            "paused" => format!(
                "⏸ Loop (paused, {meta}{}): {}",
                dash(&s.paused_reason),
                s.prompt
            ),
            "done" => format!(
                "✓ Loop finished ({fired}{}): {}",
                dash(&s.last_stop_reason),
                s.prompt
            ),
            other => format!("Loop ({other}, {meta}): {}", s.prompt),
        }
    }

    /// `set`: start a new loop (replaces any existing one).
    pub fn set(&mut self, a: &LoopArgs) -> Result<&LoopState, String> {
        let prompt = a.prompt.trim();
        if prompt.is_empty() {
            return Err("loop prompt is empty".into());
        }
        let t = now();
        let self_paced = a.interval_seconds.is_none();
        let interval = a
            .interval_seconds
            .map_or(0.0, |i| i.max(self.cfg.min_interval_seconds) as f64);
        let mut st = LoopState {
            prompt: prompt.into(),
            status: "active".into(),
            mode: if self_paced { "self_paced" } else { "interval" }.into(),
            interval_seconds: interval,
            current_delay: if self_paced {
                self.cfg.self_paced_floor_seconds as f64
            } else {
                interval
            },
            times: a.times.max(0),
            until: a.until.trim().into(),
            max_ticks: if a.forever { 0 } else { self.cfg.max_ticks },
            ticks_fired: 0,
            created_at: t,
            last_fired_at: 0.0,
            next_due_at: t,
            awaiting_response: false,
            last_response_digest: String::new(),
            paused_reason: None,
            last_stop_reason: None,
            route: Map::new(),
            queued_turn: String::new(),
            quiet: a.forever && a.later,
        };
        if a.later {
            st.next_due_at = t + st.current_delay;
        }
        self.state = Some(st);
        self.save();
        Ok(self.state.as_ref().expect("loop"))
    }

    pub fn pause(&mut self, reason: &str) -> Option<&LoopState> {
        let s = self
            .state
            .as_mut()
            .filter(|s| s.status == "active" || s.status == "paused")?;
        s.status = "paused".into();
        s.paused_reason = Some(reason.into());
        s.awaiting_response = false;
        s.queued_turn.clear();
        self.save();
        self.state.as_ref()
    }

    pub fn resume(&mut self) -> Option<&LoopState> {
        let floor = self.cfg.self_paced_floor_seconds as f64;
        let s = self.state.as_mut().filter(|s| s.status != "cleared")?;
        s.status = "active".into();
        s.paused_reason = None;
        s.awaiting_response = false;
        s.queued_turn.clear();
        s.next_due_at = now() + s.base_delay(floor).min(5.0);
        self.save();
        self.state.as_ref()
    }

    pub fn clear(&mut self) -> bool {
        match self.state.as_mut().filter(|s| s.status != "cleared") {
            None => false,
            Some(s) => {
                s.status = "cleared".into();
                self.save();
                self.state = None;
                true
            }
        }
    }

    /// `is_due`: active, not mid-wakeup, clock passed.
    pub fn is_due(&self, at: Option<f64>) -> bool {
        self.state.as_ref().is_some_and(|s| {
            s.status == "active" && !s.awaiting_response && at.unwrap_or_else(now) >= s.next_due_at
        })
    }

    /// `owns_tick`.
    pub fn owns_tick(&self, claim: &str) -> bool {
        !claim.is_empty()
            && self.state.as_ref().is_some_and(|s| {
                s.status == "active" && s.awaiting_response && s.queued_turn == claim
            })
    }

    /// `fire_tick`: claim a due tick; the wakeup message (or the raw slash command).
    pub fn fire_tick(&mut self) -> Option<String> {
        if !self.is_due(None) {
            return None;
        }
        let floor = self.cfg.self_paced_floor_seconds as f64;
        let s = self.state.as_mut()?;
        s.ticks_fired += 1;
        s.last_fired_at = now();
        s.awaiting_response = true;
        s.queued_turn = uuid::Uuid::new_v4().simple().to_string();
        s.next_due_at = s.last_fired_at + s.base_delay(floor);
        if !self.save_claimed() {
            return None;
        }
        let s = self.state.as_ref()?;
        if s.prompt.trim_start().starts_with('/') {
            return Some(s.prompt.trim().to_string());
        }
        let cadence = if s.mode == "interval" {
            format!(", {}", s.cadence_label())
        } else {
            ", self-paced".into()
        };
        let template = if s.until.is_empty() {
            WAKEUP_PROMPT_TEMPLATE
        } else {
            WAKEUP_PROMPT_WITH_UNTIL_TEMPLATE
        };
        Some(
            template
                .replace("{tick}", &s.ticks_fired.to_string())
                .replace("{cadence}", &cadence)
                .replace("{prompt}", &s.prompt)
                .replace("{until}", &s.until),
        )
    }

    /// `abandon_tick`: roll back a fired tick whose injection failed.
    pub fn abandon_tick(&mut self) {
        let Some(s) = self.state.as_mut().filter(|s| s.awaiting_response) else {
            return;
        };
        s.awaiting_response = false;
        s.queued_turn.clear();
        s.ticks_fired = (s.ticks_fired - 1).max(0);
        self.save_claimed();
    }

    fn claim_lost(&self) -> TickOutcome {
        TickOutcome {
            status: self.state.as_ref().map(|s| s.status.clone()),
            stopped: false,
            reason: "tick claim lost".into(),
            message: String::new(),
        }
    }

    fn stop(&mut self, status: &str, reason: String, message: String) -> TickOutcome {
        let Some(s) = self.state.as_mut() else {
            return self.claim_lost();
        };
        s.status = status.into();
        if status == "done" {
            s.last_stop_reason = Some(reason.clone());
        } else {
            s.paused_reason = Some(reason.clone());
        }
        if !self.save_claimed() {
            return self.claim_lost();
        }
        TickOutcome {
            status: Some(status.into()),
            stopped: true,
            reason,
            message,
        }
    }

    /// `complete_tick`: evaluate the finished wakeup turn and schedule the next one.
    pub async fn complete_tick(&mut self, last_response: &str, judge: &JudgeFn) -> TickOutcome {
        let Some(s) = self.state.as_mut().filter(|s| s.awaiting_response) else {
            return TickOutcome {
                status: self.state.as_ref().map(|s| s.status.clone()),
                stopped: false,
                reason: "no tick in flight".into(),
                message: String::new(),
            };
        };
        s.awaiting_response = false;
        s.queued_turn.clear();
        let ticks = plural(s.ticks_fired as usize, "tick");
        let (until, times, fired, max_ticks) =
            (s.until.clone(), s.times, s.ticks_fired, s.max_ticks);
        if response_signals_complete(last_response) {
            return self.stop(
                "done",
                "agent signaled the task is complete".into(),
                format!("✓ Loop finished after {ticks} — task complete."),
            );
        }
        if !until.is_empty() && !last_response.trim().is_empty() {
            let j = judge_goal(judge, &until, last_response, &[], &[], None, 0).await;
            let reason = j.reason;
            if j.verdict == "done" {
                return self.stop(
                    "done",
                    format!("stop condition met: {reason}"),
                    format!("✓ Loop finished after {ticks} — {reason}"),
                );
            }
            if j.verdict == "blocked" {
                let why = format!("stop condition judged unachievable: {reason}");
                return self.stop(
                    "paused",
                    why.clone(),
                    format!(
                        "⏸ Loop paused — {why}. /loop resume to keep going, /loop stop to end it."
                    ),
                );
            }
        }
        if times != 0 && fired >= times {
            return self.stop(
                "done",
                format!("completed the requested {times} runs"),
                format!("✓ Loop finished — ran {times}/{times} times."),
            );
        }
        if max_ticks != 0 && fired >= max_ticks {
            return self.stop(
                "paused",
                format!("tick budget exhausted ({fired}/{max_ticks})"),
                format!("⏸ Loop paused — {fired}/{max_ticks} ticks used (loops.max_ticks). /loop resume to keep going, /loop stop to end it."),
            );
        }
        let (floor, ceil) = (
            self.cfg.self_paced_floor_seconds as f64,
            self.cfg.self_paced_ceiling_seconds as f64,
        );
        let s = self.state.as_mut().expect("loop");
        if s.mode == "self_paced" {
            let d = digest_response(last_response);
            s.current_delay = if d == s.last_response_digest {
                (s.current_delay.max(floor) * 2.0).min(ceil)
            } else {
                floor
            };
            s.last_response_digest = d;
        } else {
            s.current_delay = s.interval_seconds;
        }
        s.next_due_at = now() + s.current_delay;
        if !self.save_claimed() {
            return self.claim_lost();
        }
        TickOutcome {
            status: Some("active".into()),
            stopped: false,
            reason: "loop continues".into(),
            message: String::new(),
        }
    }
}

/// `goal_blocks_loop_tick`: an active, non-parked `/goal` defers this session's loop ticks.
pub fn goal_blocks_loop_tick(store: Arc<Store>, session_id: &str, env: GoalEnv) -> bool {
    let mut g = GoalManager::new(store, session_id, 0, env);
    g.is_active() && !g.is_waiting(0)
}

/// `dispatch_loop_command` → `(output, created)`.
// ponytail: legacy `/heartbeat` rows (`heartbeat:<sid>`) are not shown or controlled here; they
// keep their own drivers upstream and hermes-rs never writes them.
pub fn dispatch_loop_command(mgr: &mut LoopManager, args: &str) -> (String, bool) {
    let arg = args.trim();
    match arg.to_lowercase().as_str() {
        "" | "status" => return (mgr.status_line(), false),
        "pause" => {
            let o = match mgr.pause("user-paused") {
                None => "No loop set.".to_string(),
                Some(s) => format!("⏸ Loop paused: {}\nUse /loop resume to continue.", s.prompt),
            };
            return (o, false);
        }
        "resume" => {
            let o = match mgr.resume() {
                None => "No loop to resume.".to_string(),
                Some(s) => format!("▶ Loop resumed ({}): {}", s.cadence_label(), s.prompt),
            };
            return (o, false);
        }
        "stop" | "clear" | "cancel" | "off" => {
            return (
                if mgr.clear() {
                    "✓ Loop stopped."
                } else {
                    "No active loop."
                }
                .into(),
                false,
            );
        }
        "help" | "--help" | "-h" => return (LOOP_HELP.into(), false),
        _ => {}
    }
    let parsed = parse_loop_args(arg);
    if let Some(e) = &parsed.error {
        if e == "empty" {
            return (
                "Usage: /loop [interval] <prompt> — see /loop help.".into(),
                false,
            );
        }
        return (format!("/loop: {e}"), false);
    }
    let replacing = mgr.has_loop();
    let ceiling = mgr.cfg.self_paced_ceiling_seconds;
    let st = match mgr.set(&parsed) {
        Ok(s) => s.clone(),
        Err(e) => return (format!("/loop: {e}"), false),
    };
    let mut lines = vec![format!(
        "↻ Loop set ({}): {}",
        st.cadence_label(),
        st.prompt
    )];
    if replacing {
        lines.push("(replaced the previous loop for this session)".into());
    }
    if parsed
        .interval_seconds
        .is_some_and(|i| (i as f64) < st.interval_seconds)
    {
        lines.push(format!(
            "(interval raised to the {} minimum — loops.min_interval_seconds)",
            format_interval(st.interval_seconds)
        ));
    }
    if st.mode == "self_paced" {
        lines.push(format!(
            "Self-paced: first check in {}; backs off up to {} while nothing changes.",
            format_interval(st.current_delay),
            format_interval(ceiling as f64)
        ));
    }
    if st.times != 0 {
        lines.push(format!(
            "Runs {}, then stops.",
            plural(st.times as usize, "time")
        ));
    }
    if !st.until.is_empty() {
        lines.push(format!("Stops when: {}", st.until));
    }
    if st.times == 0 && st.max_ticks != 0 {
        lines.push(format!(
            "Backstop budget: {} ticks (loops.max_ticks; 0 = unlimited).",
            st.max_ticks
        ));
    } else if st.times == 0 {
        lines.push("No run limit: runs until /loop stop.".into());
    }
    let first = if st.next_due_at <= st.created_at {
        "fires now, then on the cadence above".to_string()
    } else {
        format!("in {}", format_interval(st.next_due_at - st.created_at))
    };
    lines.push(format!(
        "First wakeup {first}. Controls: /loop status · pause · resume · stop."
    ));
    (lines.join("\n"), true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mgr() -> (tempfile::TempDir, LoopManager) {
        let d = tempfile::tempdir().unwrap();
        let s = Arc::new(Store::open(d.path().join("state.db"), Default::default()).unwrap());
        let cfg = LoopConfig::from_config(&Config::default());
        (d, LoopManager::new(s, "sid", cfg))
    }

    fn judge() -> JudgeFn {
        Arc::new(|_, _| {
            Box::pin(async { Ok("{\"verdict\":\"continue\",\"reason\":\"x\"}".into()) })
        })
    }

    #[test]
    fn interval_tokens_and_args() {
        assert_eq!(parse_interval_token("1h30m"), Some(5400));
        assert_eq!(parse_interval_token("90min"), Some(5400));
        assert_eq!(parse_interval_token("1.5h"), Some(5400));
        assert_eq!(parse_interval_token("3"), None);
        let a = parse_loop_args("every 5m check CI --times 3 --until green");
        assert_eq!(
            (
                a.interval_seconds,
                a.prompt.as_str(),
                a.times,
                a.until.as_str()
            ),
            (Some(300), "check CI", 3, "green")
        );
        let a = parse_loop_args("10m poll --later --forever");
        assert!(a.later && a.forever);
        assert_eq!(a.prompt, "poll");
        assert_eq!(
            parse_loop_args("5m x --times 0").error.as_deref(),
            Some("--times expects a positive integer, got '0'")
        );
        assert_eq!(
            parse_loop_args("5m").error.as_deref(),
            Some("missing prompt (usage: /loop [interval] <prompt>)")
        );
        assert_eq!(format_interval(90.0), "1m30s");
        assert_eq!(format_interval(0.0), "0s");
    }

    #[test]
    fn dispatch_sets_and_controls_a_loop() {
        let (_d, mut m) = mgr();
        let (out, created) = dispatch_loop_command(&mut m, "10s check --times 2");
        assert!(created);
        assert_eq!(
            out,
            "↻ Loop set (every 30s): check\n(interval raised to the 30s minimum — loops.min_interval_seconds)\nRuns 2 times, then stops.\nFirst wakeup fires now, then on the cadence above. Controls: /loop status · pause · resume · stop."
        );
        assert_eq!(
            dispatch_loop_command(&mut m, "pause").0,
            "⏸ Loop paused: check\nUse /loop resume to continue."
        );
        assert_eq!(
            dispatch_loop_command(&mut m, "resume").0,
            "▶ Loop resumed (every 30s): check"
        );
        assert_eq!(dispatch_loop_command(&mut m, "stop").0, "✓ Loop stopped.");
        assert_eq!(dispatch_loop_command(&mut m, "off").0, "No active loop.");
        assert_eq!(
            dispatch_loop_command(&mut m, "").0,
            "No loop set. Start one with /loop [interval] <prompt>."
        );
    }

    #[tokio::test]
    async fn ticks_fire_complete_and_stop() {
        let (_d, mut m) = mgr();
        dispatch_loop_command(&mut m, "30s check --times 2");
        let msg = m.fire_tick().unwrap();
        assert!(msg.starts_with("[/loop wakeup #1, every 30s]\nRecurring task: check\n\n"));
        // A tick in flight never double-fires.
        assert!(m.fire_tick().is_none());
        let o = m.complete_tick("still going", &judge()).await;
        assert_eq!((o.status.as_deref(), o.stopped), (Some("active"), false));
        // Not due again until the interval passed.
        assert!(!m.is_due(None));
        m.state.as_mut().unwrap().next_due_at = 0.0;
        m.save();
        m.fire_tick().unwrap();
        let o = m.complete_tick("done\nLOOP_COMPLETE", &judge()).await;
        assert_eq!(o.message, "✓ Loop finished after 2 ticks — task complete.");
        assert_eq!(
            m.status_line(),
            "✓ Loop finished (2 ticks — agent signaled the task is complete): check"
        );
    }

    #[test]
    fn a_stale_claim_never_overwrites_a_newer_row() {
        let (_d, mut m) = mgr();
        dispatch_loop_command(&mut m, "30s check");
        let mut other = LoopManager::new(m.store.clone(), "sid", m.cfg);
        other.clear();
        assert!(m.fire_tick().is_none());
        assert!(!m.has_loop());
    }
}
