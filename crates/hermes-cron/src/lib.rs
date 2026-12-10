//! hermes-cron: the profile's scheduled jobs (`cron/` package of upstream Hermes Agent).
//!
//! * [`store::CronStore`] owns `<home>/cron/` — `jobs.json` (exact upstream format, unknown keys
//!   kept), the `.jobs.lock` / `.fire-*.lock` / `.tick.lock` flock fences, run output files and
//!   liveness markers.
//! * [`jobs`] is the job CRUD + run bookkeeping API the `cronjob` tool and `hermes-rs cron` use.
//! * [`due`] is the due scan, [`scheduler::Scheduler`] the tick loop the Owner runs; firing a
//!   job and sending its output go through the caller's [`scheduler::CronHooks`].
//! * [`ledger`], [`deliveries`] and [`notepad`] are `executions.db`, `deliveries.db` and
//!   `notepad.db` with upstream's schemas.

pub mod clock;
pub mod deliveries;
pub mod delivery;
pub mod due;
pub mod jobs;
pub mod ledger;
pub mod lifecycle;
pub mod notepad;
pub mod notices;
pub mod policy;
pub mod procs;
pub mod schedule;
pub mod scheduler;
pub mod store;

pub use jobs::{CreateJob, MarkRun};
pub use scheduler::{CronHooks, DeliveryRequest, RunOutcome, Scheduler};
pub use store::{CronSettings, CronStore, Job};

/// Errors of the cron store. `Invalid` carries upstream's `ValueError` text verbatim (shown to
/// users and the model); `Store` is a corrupt/unreadable store (`RuntimeError`).
#[derive(Debug, thiserror::Error)]
pub enum CronError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Store(String),
    #[error("{message}")]
    Ambiguous { message: String, matches: Vec<Job> },
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Db(#[from] rusqlite::Error),
}

pub type Result<T, E = CronError> = std::result::Result<T, E>;
