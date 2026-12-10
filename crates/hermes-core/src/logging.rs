//! File logging in upstream's layout (`hermes_logging.py`): `<home>/logs/agent.log` (configured
//! level), `errors.log` (WARNING+), `gateway.log` / `gui.log` per mode, size-rotated like Python's
//! `RotatingFileHandler`, formatted `%(asctime)s %(levelname)s%(session_tag)s %(name)s: %(message)s`.
//!
//! A span carrying a `session_id` field tags every event inside it with ` [<id>]`.

use crate::config::Config;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt;

/// Which extra component log a process writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// CLI/agent only (`agent.log`, `errors.log`).
    Cli,
    /// Adds `gateway.log` (gateway + platform adapters).
    Gateway,
    /// Adds `gui.log` (dashboard / TUI backend).
    Gui,
}

/// Overrides for [`init`]; `None` falls back to `config.yaml` `logging.*`, then upstream defaults.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// `DEBUG`, `INFO`, `WARNING`, `ERROR`.
    pub level: Option<String>,
    /// Rotation size of `agent.log` in MiB (default 5).
    pub max_size_mb: Option<u64>,
    /// Rotated copies kept for `agent.log` (default 3).
    pub backup_count: Option<u32>,
    /// `--verbose`: DEBUG to stderr.
    pub verbose: bool,
    /// Secret redaction applied to every formatted line (`RedactingFormatter`).
    pub redact: Option<fn(&str) -> String>,
}

const MIB: u64 = 1024 * 1024;
const NOISY: &[&str] = &[
    "hyper",
    "reqwest",
    "rustls",
    "h2",
    "tungstenite",
    "tokio_tungstenite",
    "mio",
    "want",
];

struct Sink {
    path: PathBuf,
    level: Level,
    max_bytes: u64,
    backups: u32,
    prefixes: &'static [&'static str],
    file: Mutex<Option<File>>,
}

impl Sink {
    fn new(
        path: PathBuf,
        level: Level,
        max_bytes: u64,
        backups: u32,
        prefixes: &'static [&'static str],
    ) -> Self {
        Sink {
            path,
            level,
            max_bytes,
            backups,
            prefixes,
            file: Mutex::new(None),
        }
    }

    fn accepts(&self, level: &Level, target: &str) -> bool {
        level <= &self.level
            && (self.prefixes.is_empty() || self.prefixes.iter().any(|p| target.starts_with(p)))
    }

    fn write(&self, line: &str) {
        let Ok(mut guard) = self.file.lock() else {
            return;
        };
        let open = || {
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
        };
        let _ = (|| -> io::Result<()> {
            let size = fs::metadata(&self.path).map_or(0, |m| m.len());
            if self.max_bytes > 0 && size + line.len() as u64 >= self.max_bytes {
                *guard = None;
                rotate(&self.path, self.backups)?;
            }
            if guard.is_none() {
                *guard = Some(open()?);
            }
            guard.as_mut().expect("opened").write_all(line.as_bytes())
        })();
    }
}

/// `RotatingFileHandler.doRollover`: `f.N-1 → f.N`, …, `f → f.1`; beyond `backups` is dropped.
fn rotate(path: &Path, backups: u32) -> io::Result<()> {
    let numbered = |n: u32| PathBuf::from(format!("{}.{n}", path.display()));
    let r = if backups == 0 {
        fs::remove_file(path)
    } else {
        let _ = fs::remove_file(numbered(backups));
        for n in (1..backups).rev() {
            let _ = fs::rename(numbered(n), numbered(n + 1));
        }
        fs::rename(path, numbered(1))
    };
    match r {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

struct SessionTag(String);

#[derive(Default)]
struct Fields {
    message: String,
    extra: String,
    session: Option<String>,
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "message" => self.message.push_str(value),
            "session_id" => self.session = Some(value.to_owned()),
            name => {
                let _ = write!(self.extra, " {name}={value}");
            }
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        match field.name() {
            "message" => {
                let _ = write!(self.message, "{value:?}");
            }
            "session_id" => self.session = Some(format!("{value:?}").trim_matches('"').to_owned()),
            name => {
                let _ = write!(self.extra, " {name}={value:?}");
            }
        }
    }
}

struct HermesLayer {
    sinks: Vec<Sink>,
    stderr: bool,
    redact: Option<fn(&str) -> String>,
}

fn level_name(l: &Level) -> &'static str {
    match *l {
        Level::ERROR => "ERROR",
        Level::WARN => "WARNING",
        Level::INFO => "INFO",
        _ => "DEBUG",
    }
}

impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for HermesLayer {
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let mut f = Fields::default();
        attrs.record(&mut f);
        if let (Some(s), Some(span)) = (f.session, ctx.span(id)) {
            span.extensions_mut().insert(SessionTag(s));
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let meta = event.metadata();
        let target = meta.target();
        if NOISY.iter().any(|n| target.starts_with(n)) && *meta.level() > Level::WARN {
            return;
        }
        let wanted: Vec<&Sink> = self
            .sinks
            .iter()
            .filter(|s| s.accepts(meta.level(), target))
            .collect();
        let to_stderr = self.stderr;
        if wanted.is_empty() && !to_stderr {
            return;
        }
        let mut f = Fields::default();
        event.record(&mut f);
        let session = f.session.or_else(|| {
            ctx.event_scope(event)?
                .find_map(|span| span.extensions().get::<SessionTag>().map(|t| t.0.clone()))
        });
        let tag = session.map(|s| format!(" [{s}]")).unwrap_or_default();
        let name = target.replace("::", ".");
        let level = level_name(meta.level());
        let msg = format!("{}{}", f.message, f.extra);
        let msg = match self.redact {
            Some(r) => r(&msg),
            None => msg,
        };
        let now = chrono::Local::now();
        if !wanted.is_empty() {
            let line = format!(
                "{} {level}{tag} {name}: {msg}\n",
                now.format("%Y-%m-%d %H:%M:%S,%3f")
            );
            for s in wanted {
                s.write(&line);
            }
        }
        if to_stderr {
            eprintln!("{} - {name} - {level}{tag} - {msg}", now.format("%H:%M:%S"));
        }
    }
}

fn parse_level(s: &str) -> Level {
    match s.trim().to_uppercase().as_str() {
        "DEBUG" | "TRACE" => Level::DEBUG,
        "WARNING" | "WARN" => Level::WARN,
        "ERROR" | "CRITICAL" => Level::ERROR,
        _ => Level::INFO,
    }
}

/// Install the global file logger for `home` (`setup_logging`); returns the `logs/` dir.
/// A second call in the same process is a no-op for the subscriber.
pub fn init(home: &Path, config: &Config, mode: Mode, opts: &Options) -> io::Result<PathBuf> {
    let log_dir = home.join("logs");
    fs::create_dir_all(&log_dir)?;
    let cfg_level = config.get_str("logging.level");
    let level = parse_level(opts.level.as_deref().or(cfg_level).unwrap_or("INFO"));
    let pos = |v: Option<i64>| v.filter(|v| *v > 0);
    let max_mb = opts
        .max_size_mb
        .or_else(|| pos(config.get_i64("logging.max_size_mb")).map(|v| v as u64))
        .unwrap_or(5);
    let backups = opts
        .backup_count
        .or_else(|| pos(config.get_i64("logging.backup_count")).map(|v| v as u32))
        .unwrap_or(3);
    let mut sinks = vec![
        Sink::new(log_dir.join("agent.log"), level, max_mb * MIB, backups, &[]),
        Sink::new(log_dir.join("errors.log"), Level::WARN, 2 * MIB, 2, &[]),
    ];
    match mode {
        Mode::Gateway => sinks.push(Sink::new(
            log_dir.join("gateway.log"),
            Level::INFO,
            5 * MIB,
            3,
            &["hermes_gateway", "hermes_platforms"],
        )),
        Mode::Gui => sinks.push(Sink::new(
            log_dir.join("gui.log"),
            Level::INFO,
            10 * MIB,
            5,
            &["hermes_api"],
        )),
        Mode::Cli => {}
    }
    let max = if opts.verbose {
        Level::DEBUG
    } else {
        sinks.iter().map(|s| s.level).max().unwrap_or(Level::INFO)
    };
    let layer = HermesLayer {
        sinks,
        stderr: opts.verbose,
        redact: opts.redact,
    }
    .with_filter(tracing_subscriber::filter::LevelFilter::from_level(max));
    let _ = tracing_subscriber::registry().with(layer).try_init();
    Ok(log_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_shifts_numbered_copies_and_drops_the_oldest() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("agent.log");
        let sink = Sink::new(p.clone(), Level::INFO, 10, 2, &[]);
        for line in ["aaaaaa\n", "bbbbbb\n", "cccccc\n", "dddddd\n"] {
            sink.write(line);
        }
        assert_eq!(fs::read_to_string(&p).unwrap(), "dddddd\n");
        assert_eq!(
            fs::read_to_string(dir.path().join("agent.log.1")).unwrap(),
            "cccccc\n"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("agent.log.2")).unwrap(),
            "bbbbbb\n"
        );
        assert!(!dir.path().join("agent.log.3").exists());
    }

    #[test]
    fn component_sinks_filter_by_target() {
        let s = Sink::new(PathBuf::new(), Level::INFO, 0, 0, &["hermes_gateway"]);
        assert!(s.accepts(&Level::INFO, "hermes_gateway::run"));
        assert!(!s.accepts(&Level::INFO, "hermes_agent::loop"));
        assert!(!s.accepts(&Level::DEBUG, "hermes_gateway::run"));
    }
}
