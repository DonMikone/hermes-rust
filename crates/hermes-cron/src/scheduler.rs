//! The tick loop the Owner runs (`cron/scheduler.py`, `cron/scheduler_tick.py`,
//! `cron/scheduler_bookkeeping.py`): `.tick.lock` at-most-once ticks, the pre-run advance,
//! `max_parallel_jobs`, the fire claim with its heartbeat, output files, failure notices,
//! delivery through the durable queue, and the run's terminal bookkeeping.
//!
//! Running the job (prompt assembly, scripts, the agent turn) and sending to a platform are the
//! caller's [`CronHooks`] — upstream `cron.submit` semantics with the gateway owning both.

use hermes_core::config::truthy;
use hermes_core::fsutil::FileLock;
use std::fs::OpenOptions;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use tokio::sync::Semaphore;

use crate::deliveries;
use crate::delivery::{self, HomeChannels};
use crate::jobs::{ClaimOpts, MarkRun, NOT_RUNNABLE_ERROR, cancel, is_recurring, label, text};
use crate::ledger;
use crate::notices::{self, BLOCKED_CONFIG_MARKER, BLOCKED_CONFIG_SILENT_MARKER};
use crate::policy::{quota_hold, retry};
use crate::store::{CronStore, Job};
use crate::{CronError, Result};

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

pub const TICKER_INTERVAL: Duration = Duration::from_secs(60);
pub const RUN_CLAIM_HEARTBEAT: Duration = Duration::from_secs(60);
const FIRE_CLAIM_HEARTBEAT_GRACE: Duration = Duration::from_secs(180);
const FIRE_CLAIM_MISS_CONFIRM: Duration = Duration::from_secs(1);
const DEAD_OWNER_REAP_INTERVAL: Duration = Duration::from_secs(300);
pub const EMPTY_RESPONSE_ERROR: &str =
    "Agent completed but produced empty response (model error, timeout, or misconfiguration)";
const OWNERSHIP_LOST_INTERRUPTED: &str = "Interrupted by shutdown before terminal completion.";

/// What one run produced: upstream `run_job`'s `(success, output, final_response, error)` plus
/// the transient-failure facts the bookkeeping needs.
#[derive(Debug, Clone, Default)]
pub struct RunOutcome {
    pub success: bool,
    /// The run document saved under `cron/output/<job>/<timestamp>.md`.
    pub output: String,
    /// The text delivered on success (`[SILENT]` suppresses delivery).
    pub final_response: String,
    pub error: Option<String>,
    /// The model was never reached (zero API calls, transient network error).
    pub model_unreachable: bool,
    /// The session store stayed locked before any tool ran.
    pub storage_busy: bool,
    /// A provider quota window closed for this many seconds (`retry after <N>s`).
    pub quota_hold_seconds: Option<f64>,
    /// Provider-specific failure notice from the shared error classifier, if classified.
    pub provider_failure_notice: Option<String>,
}

/// Per-run context handed to [`CronHooks::run_job`].
#[derive(Clone)]
pub struct RunContext {
    pub execution_id: String,
    /// The one-fire `manual_run_prompt` of a run-now.
    pub extra_prompt: Option<String>,
    pub cancel: CancelSignal,
}

/// Cancellation seen by a running job: fire-claim loss or an operator `cron cancel`.
#[derive(Clone)]
pub struct CancelSignal {
    lost: Arc<AtomicBool>,
    store: Arc<CronStore>,
    execution_id: String,
}

impl CancelSignal {
    pub fn is_cancelled(&self) -> bool {
        self.lost.load(Ordering::SeqCst) || self.operator_cancelled()
    }
    pub fn operator_cancelled(&self) -> bool {
        cancel::cancel_requested(&self.store, &self.execution_id)
    }
    /// Why the run is being torn down.
    pub fn reason(&self) -> String {
        if self.operator_cancelled() {
            cancel::cancel_reason(&self.store, &self.execution_id)
        } else {
            "cron fire ownership was lost".into()
        }
    }
}

/// One send of a run's output (or failure notice) to its resolved targets.
#[derive(Debug, Clone)]
pub struct DeliveryRequest {
    pub job: Job,
    /// Wrapped (per `wrap_response`) and redacted text.
    pub content: String,
    /// `{platform, chat_id, thread_id, _resolved_from}` targets.
    pub targets: Vec<Map<String, Value>>,
    /// Parallel to `targets`: whether the target may receive the transcript mirror.
    pub mirror: Vec<bool>,
    pub for_failure: bool,
}

/// The caller's side of a fire.
pub trait CronHooks: Send + Sync + 'static {
    /// Run the job (prompt build, script, agent turn) and return its outcome.
    fn run_job(&self, job: Job, ctx: RunContext) -> BoxFuture<RunOutcome>;
    /// Send to the targets; `Some(error)` when any target failed.
    fn deliver(&self, req: DeliveryRequest) -> BoxFuture<Option<String>>;
    /// Home channels for `origin` / `all` / bare-platform targets.
    fn homes(&self) -> Arc<dyn HomeChannels>;
    /// `can_dispatch`: false while a gateway drain holds dispatch.
    fn can_dispatch(&self) -> bool {
        true
    }
}

/// Result of [`Scheduler::run_now`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunNow {
    pub ran: bool,
    pub message: String,
}

/// The per-home cron ticker.
pub struct Scheduler<H: CronHooks> {
    store: Arc<CronStore>,
    hooks: Arc<H>,
    pool: Mutex<(Option<usize>, Option<Arc<Semaphore>>)>,
    last_reap: Mutex<Option<Instant>>,
    /// "cron paused" was logged for the current Pause (re-armed on resume).
    pause_logged: std::sync::atomic::AtomicBool,
}

/// `_acquire_tick_lock`: non-blocking flock of `<cron>/.tick.lock`; `None` on contention.
pub fn acquire_tick_lock(store: &CronStore) -> Result<Option<FileLock>> {
    CronStore::ensure_cron_dir(store.cron_dir())?;
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(store.cron_dir().join(".tick.lock"))?;
    match FileLock::try_lock(file) {
        Ok(None) => {
            tracing::info!("Tick skipped — another instance holds the lock");
            Ok(None)
        }
        Ok(lock) => Ok(lock),
        Err(e) => {
            tracing::error!("Cron tick could not acquire tick lock: {e}");
            Err(e.into())
        }
    }
}

async fn blocking<T: Send + 'static>(
    store: &Arc<CronStore>,
    f: impl FnOnce(&CronStore) -> T + Send + 'static,
) -> T {
    let s = store.clone();
    tokio::task::spawn_blocking(move || f(&s))
        .await
        .expect("cron blocking task panicked")
}

fn blocked_config_text(error: &str) -> Option<(bool, String)> {
    let silent = error.starts_with(BLOCKED_CONFIG_SILENT_MARKER);
    if !silent && !error.starts_with(BLOCKED_CONFIG_MARKER) {
        return None;
    }
    let re = regex::Regex::new(r"\[blocked_config[^\]]*\]\s*").expect("static regex");
    Some((silent, re.replace_all(error, "").trim().to_owned()))
}

impl<H: CronHooks> Scheduler<H> {
    pub fn new(store: Arc<CronStore>, hooks: Arc<H>) -> Arc<Self> {
        Arc::new(Scheduler {
            store,
            hooks,
            pool: Mutex::new((None, None)),
            last_reap: Mutex::new(None),
            pause_logged: std::sync::atomic::AtomicBool::new(false),
        })
    }

    pub fn store(&self) -> &Arc<CronStore> {
        &self.store
    }

    /// `check_paused("cron")`: true while the home's Pause (ESTOP) is engaged; logs once per
    /// engagement.
    fn paused(&self) -> bool {
        use std::sync::atomic::Ordering;
        let home = self.store.home();
        if !hermes_core::estop::is_engaged(home) {
            self.pause_logged.store(false, Ordering::Relaxed);
            return false;
        }
        if !self.pause_logged.swap(true, Ordering::Relaxed) {
            let reason = hermes_core::estop::state(home)
                .and_then(|s| s.reason)
                .map_or_else(String::new, |r| format!(" (reason: {r})"));
            tracing::info!(
                "cron paused by global emergency stop{reason} — remove with `hermes-rs resume` ({})",
                home.join(hermes_core::estop::SENTINEL_NAME).display()
            );
        }
        true
    }

    /// Per-home parallel pool sized by `max_parallel_jobs` (`None` = unbounded).
    fn pool(&self) -> Option<Arc<Semaphore>> {
        let max = self.store.settings().max_parallel_jobs;
        let mut p = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        if p.0 != max || (max.is_some() && p.1.is_none()) {
            *p = (max, max.map(|n| Arc::new(Semaphore::new(n))));
        }
        p.1.clone()
    }

    fn maybe_reap(&self) {
        let mut last = self.last_reap.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_some_and(|t| t.elapsed() < DEAD_OWNER_REAP_INTERVAL) {
            return;
        }
        *last = Some(Instant::now());
        match ledger::recover_interrupted_executions(&self.store) {
            Ok(n) if n > 0 => tracing::warn!(
                "Reclaimed {n} cron execution(s) whose owner process died before reaching a terminal state (marked unknown)"
            ),
            Ok(_) => {}
            Err(e) => tracing::debug!("Dead-owner execution reclaim failed: {e}"),
        }
    }

    /// One tick: returns how many jobs were dispatched (0 when another ticker holds the lock).
    /// `sync` waits for every dispatched run to finish before returning.
    pub async fn tick(self: &Arc<Self>, sync: bool) -> Result<usize> {
        let me = self.clone();
        let prepared =
            tokio::task::spawn_blocking(move || -> Result<Option<(FileLock, Vec<Job>)>> {
                let store = &me.store;
                let Some(lock) = acquire_tick_lock(store)? else {
                    return Ok(None);
                };
                if me.paused() {
                    return Ok(Some((lock, Vec::new())));
                }
                if !me.hooks.can_dispatch() {
                    tracing::debug!("Cron dispatch paused while gateway drains existing work");
                    store.note_dispatch_held(hermes_core::now());
                    return Ok(Some((lock, Vec::new())));
                }
                me.maybe_reap();
                let mut due = store.get_due_jobs()?;
                if due.is_empty() {
                    return Ok(Some((lock, due)));
                }
                let ids: Vec<String> = due.iter().map(|j| text(j, "id")).collect();
                match store.advance_next_runs(&ids) {
                    Ok(_) => {}
                    Err(CronError::Io(e)) => {
                        tracing::warn!("skipped recurring job(s): advance not persisted: {e}");
                        due.retain(|j| !is_recurring(j));
                    }
                    Err(e) => return Err(e),
                }
                Ok(Some((lock, due)))
            })
            .await
            .expect("cron tick task panicked")?;
        let Some((lock, due)) = prepared else {
            return Ok(0);
        };
        let pool = self.pool();
        let mut handles = Vec::new();
        for job in due {
            if let Some(h) = self.submit(job, pool.clone()).await {
                handles.push(h);
            }
        }
        let n = handles.len();
        if sync {
            for h in handles {
                if let Err(e) = h.await {
                    tracing::error!("Cron job future failed: {e}");
                }
            }
        }
        drop(lock);
        Ok(n)
    }

    /// `_submit_with_guard`: in-flight dedup, execution receipt, then the pooled run.
    async fn submit(
        self: &Arc<Self>,
        job: Job,
        pool: Option<Arc<Semaphore>>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let id = text(&job, "id");
        if !self.store.try_register_running(&id) {
            tracing::info!("Job '{}' already running — skipping", label(&job));
            return None;
        }
        let scheduled = job
            .get("_scheduled_instant")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let jid = id.clone();
        let created = blocking(&self.store, move |s| {
            ledger::create_execution(s, &jid, "builtin", scheduled.as_deref())
        })
        .await;
        let execution = match created {
            Ok(e) => e,
            Err(e) => {
                self.store.release_running(&id);
                if crate::jobs::schedule_kind(&job) == Some("once") {
                    let jid = id.clone();
                    let _ = blocking(&self.store, move |s| s.clear_run_claim(&jid)).await;
                }
                tracing::error!(
                    "Job '{}' not dispatched: execution creation failed: {e}",
                    label(&job)
                );
                return None;
            }
        };
        let eid = execution["id"].as_str().unwrap_or("").to_owned();
        let me = self.clone();
        Some(tokio::spawn(async move {
            let _permit = match pool {
                Some(p) => p.acquire_owned().await.ok(),
                None => None,
            };
            me.process_due_job(job, eid).await;
            me.store.release_running(&id);
        }))
    }

    /// `_process_due_job`: claim the fire when the worker starts, then run it.
    async fn process_due_job(self: &Arc<Self>, job: Job, execution_id: String) {
        let id = text(&job, "id");
        let jid = id.clone();
        let claimed = blocking(&self.store, move |s| {
            s.claim_job_for_fire(&jid, &ClaimOpts::default())
        })
        .await;
        match claimed {
            Ok(Some(mut claimed)) => {
                claimed.insert("execution_id".into(), json!(execution_id));
                claimed.insert(
                    "_scheduled_instant".into(),
                    job.get("_scheduled_instant")
                        .cloned()
                        .unwrap_or(Value::Null),
                );
                self.run_one_job(claimed, None).await;
            }
            Ok(None) => {
                let _ = blocking(&self.store, move |s| {
                    ledger::finish_execution(
                        s,
                        &execution_id,
                        false,
                        Some("Fire claim lost; execution was not started."),
                        None,
                        false,
                    )
                })
                .await;
            }
            Err(e) => {
                let msg = format!("Fire claim failed: {e}");
                blocking(&self.store, move |s| {
                    ledger::settle_unstarted_execution(s, &execution_id, &id, &msg)
                })
                .await;
            }
        }
    }

    /// Run-now (`hermes cron run`, the `cronjob` tool's run): an off-tick extra fire that keeps
    /// the pending occurrence. Refuses paused jobs with [`NOT_RUNNABLE_ERROR`].
    pub async fn run_now(
        self: &Arc<Self>,
        job_ref: &str,
        extra_prompt: Option<String>,
    ) -> Result<RunNow> {
        let r = job_ref.to_owned();
        let job = blocking(&self.store, move |s| s.resolve_job_ref(&r)).await?;
        let Some(job) = job else {
            return Ok(RunNow {
                ran: false,
                message: format!("Job '{job_ref}' not found."),
            });
        };
        if !crate::jobs::is_job_runnable(&job) {
            return Err(CronError::Invalid(NOT_RUNNABLE_ERROR.into()));
        }
        let id = text(&job, "id");
        if !self.store.try_register_running(&id) {
            return Ok(RunNow {
                ran: false,
                message: "Job is already being fired by the scheduler.".into(),
            });
        }
        let jid = id.clone();
        let claimed = blocking(&self.store, move |s| {
            s.claim_job_for_fire(
                &jid,
                &ClaimOpts {
                    manual: true,
                    ..ClaimOpts::default()
                },
            )
        })
        .await;
        let result = match claimed {
            Ok(Some(mut claimed)) => {
                let jid = id.clone();
                match blocking(&self.store, move |s| {
                    ledger::create_execution(s, &jid, "manual", None)
                })
                .await
                {
                    Ok(e) => {
                        claimed.insert("execution_id".into(), e["id"].clone());
                        self.run_one_job(claimed, extra_prompt).await;
                        Ok(RunNow {
                            ran: true,
                            message: format!("Job '{}' ran.", label(&job)),
                        })
                    }
                    Err(e) => Err(e),
                }
            }
            Ok(None) => Ok(RunNow {
                ran: false,
                message: "Job is already being fired by the scheduler.".into(),
            }),
            Err(e) => Err(e),
        };
        self.store.release_running(&id);
        result
    }

    /// `run_one_job`: execute → save output → deliver → mark, keeping the fire claim alive.
    pub async fn run_one_job(self: &Arc<Self>, job: Job, extra_prompt: Option<String>) {
        let id = text(&job, "id");
        let execution_id = text(&job, "execution_id");
        let extra_prompt = extra_prompt.or_else(|| {
            (job.get("manual_run_prompt").is_some_and(truthy)
                && job.get("manual_run_at").is_some_and(truthy))
            .then(|| text(&job, "manual_run_prompt"))
        });
        let owner = job
            .get("fire_claim")
            .and_then(|c| c.get("by"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let lost = Arc::new(AtomicBool::new(false));
        let mut heartbeat = None;
        if let Some(owner) = owner.clone() {
            let (jid, o) = (id.clone(), owner.clone());
            match blocking(&self.store, move |s| s.heartbeat_fire_claim(&jid, &o)).await {
                Ok(true) => {}
                Ok(false) | Err(_) => {
                    tracing::warn!(
                        "Job '{id}': fire claim ownership was already lost before execution"
                    );
                    self.finish_lost(
                        &execution_id,
                        "Fire claim ownership lost before execution started.",
                    )
                    .await;
                    return;
                }
            }
            heartbeat = Some(self.spawn_heartbeat(id.clone(), owner, lost.clone()));
        }
        let me = self.clone();
        let body = me
            .run_body(job, execution_id.clone(), extra_prompt, owner, lost.clone())
            .await;
        if let Some(h) = heartbeat {
            h.abort();
        }
        if let Err(e) = body {
            tracing::error!("Error processing job {id}: {e}");
        }
        cancel::clear_cancel(&self.store, &execution_id);
        self.store.clear_self_removed(&id);
    }

    fn spawn_heartbeat(
        self: &Arc<Self>,
        id: String,
        owner: String,
        lost: Arc<AtomicBool>,
    ) -> tokio::task::JoinHandle<()> {
        let store = self.store.clone();
        tokio::spawn(async move {
            let mut confirmed = Instant::now();
            loop {
                tokio::time::sleep(RUN_CLAIM_HEARTBEAT).await;
                let (j, o) = (id.clone(), owner.clone());
                match blocking(&store, move |s| s.heartbeat_fire_claim(&j, &o)).await {
                    Ok(true) => confirmed = Instant::now(),
                    Ok(false) => {
                        let j = id.clone();
                        if blocking(&store, move |s| s.self_removal_delivery_allowed(&j)).await {
                            continue;
                        }
                        tokio::time::sleep(FIRE_CLAIM_MISS_CONFIRM).await;
                        let (j, o) = (id.clone(), owner.clone());
                        if matches!(
                            blocking(&store, move |s| s.heartbeat_fire_claim(&j, &o)).await,
                            Ok(true)
                        ) {
                            confirmed = Instant::now();
                            continue;
                        }
                        tracing::warn!(
                            "Job '{id}': fire claim ownership lost; interrupting stale run"
                        );
                        lost.store(true, Ordering::SeqCst);
                        return;
                    }
                    Err(_) if confirmed.elapsed() >= FIRE_CLAIM_HEARTBEAT_GRACE => {
                        tracing::warn!(
                            "Job '{id}': fire_claim could not be renewed; interrupting uncertain run"
                        );
                        lost.store(true, Ordering::SeqCst);
                        return;
                    }
                    Err(_) => {}
                }
            }
        })
    }

    /// `finish_lost_execution`: a pending operator cancel books `cancelled`, else `failed`.
    async fn finish_lost(&self, execution_id: &str, error: &str) {
        let (eid, err) = (execution_id.to_owned(), error.to_owned());
        let _ = blocking(&self.store, move |s| {
            if cancel::cancel_requested(s, &eid) {
                let reason = cancel::cancel_reason(s, &eid);
                ledger::finish_execution(s, &eid, false, Some(&reason), None, true)
            } else {
                ledger::finish_execution(s, &eid, false, Some(&err), None, false)
            }
        })
        .await;
    }

    /// The fence's `lost()`: re-validate the claim (a self-removed record keeps ownership).
    async fn claim_lost(&self, id: &str, owner: &Option<String>, lost: &AtomicBool) -> bool {
        let Some(owner) = owner.clone() else {
            return false;
        };
        let jid = id.to_owned();
        if blocking(&self.store, move |s| s.self_removal_delivery_allowed(&jid)).await {
            return false;
        }
        let latched = lost.load(Ordering::SeqCst);
        let jid = id.to_owned();
        match blocking(&self.store, move |s| s.heartbeat_fire_claim(&jid, &owner)).await {
            Ok(true) => false,
            Ok(false) => {
                lost.store(true, Ordering::SeqCst);
                true
            }
            Err(_) => latched,
        }
    }

    /// `_record_fire_ownership_lost`.
    async fn record_ownership_lost(&self, job: &Job, owner: &Option<String>, execution_id: &str) {
        let id = text(job, "id");
        if let Some(o) = owner.clone() {
            let (jid, o2) = (id.clone(), o.clone());
            if matches!(
                blocking(&self.store, move |s| s.heartbeat_fire_claim(&jid, &o2)).await,
                Ok(true)
            ) {
                let m = MarkRun {
                    error: Some(OWNERSHIP_LOST_INTERRUPTED.into()),
                    expected_fire_owner: Some(o),
                    ladder_rung: retry::is_retry_run(job),
                    ..MarkRun::default()
                };
                let eid = execution_id.to_owned();
                let _ = blocking(&self.store, move |s| {
                    let _ = s.mark_job_run(&id, &m);
                    ledger::finish_execution(
                        s,
                        &eid,
                        false,
                        Some(OWNERSHIP_LOST_INTERRUPTED),
                        None,
                        false,
                    )
                })
                .await;
                return;
            }
        }
        self.finish_lost(
            execution_id,
            "Fire claim ownership lost; stale result was discarded.",
        )
        .await;
    }

    /// `_deliver_result`: resolve the lane, wrap + redact, hand to the hook.
    pub async fn deliver_result(
        &self,
        job: &mut Job,
        content: &str,
        for_failure: bool,
    ) -> Option<String> {
        job.shift_remove("_notification_all_targets_suppressed");
        let homes = self.hooks.homes();
        let mut skipped = Vec::new();
        let targets = delivery::resolve_targets(job, for_failure, homes.as_ref(), &mut skipped);
        if targets.is_empty() {
            let lane =
                delivery::normalize_deliver_value(delivery::delivery_lane_value(job, for_failure));
            if lane == "local" || (lane == "origin" && skipped.is_empty()) {
                if lane == "origin" {
                    tracing::info!(
                        "Job '{}': deliver=origin but no origin or home channels — skipping delivery (output saved in last_output)",
                        label(job)
                    );
                }
                return None;
            }
            let msg = std::iter::once(format!("no delivery target resolved for deliver={lane}"))
                .chain(skipped)
                .collect::<Vec<_>>()
                .join("; ");
            tracing::warn!("Job '{}': {msg}", text(job, "id"));
            return Some(msg);
        }
        let settings = self.store.settings();
        let wrap = match job.get("wrap_response") {
            Some(Value::Bool(b)) => *b,
            _ => settings.wrap_response,
        };
        let body = if wrap {
            let task = label(job);
            format!(
                "Cronjob Response: {task}\n(job_id: {})\n-------------\n\n{content}\n\nTo stop or manage this job, send me a new message (e.g. \"stop reminder {task}\").",
                text(job, "id")
            )
        } else {
            content.to_owned()
        };
        let mirror = targets
            .iter()
            .map(|t| delivery::target_mirror_eligible(job, t, settings.mirror_delivery))
            .collect();
        // ponytail: media directives, live/standalone lanes and per-target verification are the
        // hook's (gateway adapters); `last_delivery_unverified` is left to it.
        self.hooks
            .deliver(DeliveryRequest {
                job: job.clone(),
                content: notices::redact(&body),
                targets,
                mirror,
                for_failure,
            })
            .await
    }

    /// Deliver every pending row of `deliveries.db` (leftovers of an earlier process).
    pub async fn drain_delivery_queue(&self, only: Option<String>) -> Result<usize> {
        blocking(&self.store, deliveries::recover_abandoned).await?;
        let mut n = 0;
        loop {
            let o = only.clone();
            let Some(mut row) = blocking(&self.store, move |s| {
                deliveries::claim_next(s, o.as_deref())
            })
            .await?
            else {
                break;
            };
            let error = self
                .deliver_result(&mut row.job, &row.content, row.for_failure)
                .await;
            let suppressed = row
                .job
                .get("_notification_all_targets_suppressed")
                .is_some_and(truthy);
            let eid = row.execution_id.clone();
            let job_id = text(&row.job, "id");
            blocking(&self.store, move |s| -> Result<()> {
                let finished = deliveries::finish(s, &eid, error.as_deref(), suppressed);
                deliveries::forget_active(&eid);
                if finished? {
                    deliveries::settle_quietly(s, &job_id, &eid);
                }
                Ok(())
            })
            .await?;
            n += 1;
            if only.is_some() {
                break;
            }
        }
        Ok(n)
    }

    /// `_run_one_job_body`.
    async fn run_body(
        self: Arc<Self>,
        job: Job,
        execution_id: String,
        extra_prompt: Option<String>,
        owner: Option<String>,
        lost: Arc<AtomicBool>,
    ) -> Result<()> {
        let id = text(&job, "id");
        let mut job = job;
        job.insert("execution_id".into(), json!(execution_id));
        let jid = id.clone();
        if !blocking(&self.store, move |s| s.claim_dispatch(&jid)).await? {
            tracing::info!(
                "Job '{}': one-shot dispatch limit reached — skipping",
                label(&job)
            );
            let eid = execution_id.clone();
            blocking(&self.store, move |s| {
                ledger::finish_execution(
                    s,
                    &eid,
                    false,
                    Some("Dispatch claim rejected; execution was not started."),
                    None,
                    false,
                )
            })
            .await?;
            return Ok(());
        }
        let eid = execution_id.clone();
        if blocking(&self.store, move |s| {
            ledger::mark_execution_running(s, &eid)
        })
        .await?
        .is_none()
        {
            tracing::warn!("Cron job {id} lost execution ownership before start; skipping");
            return Ok(());
        }
        let ctx = RunContext {
            execution_id: execution_id.clone(),
            extra_prompt,
            cancel: CancelSignal {
                lost: lost.clone(),
                store: self.store.clone(),
                execution_id: execution_id.clone(),
            },
        };
        let hooks = self.hooks.clone();
        let run_job = job.clone();
        let outcome = tokio::spawn(async move { hooks.run_job(run_job, ctx).await }).await;
        let outcome = match outcome {
            Ok(o) => o,
            Err(e) => {
                return self
                    .crash_path(job, &execution_id, &owner, &lost, e.to_string())
                    .await;
            }
        };

        // An operator cancel is booked before claim-loss handling.
        if cancel::cancel_requested(&self.store, &execution_id) {
            let reason = cancel::cancel_reason(&self.store, &execution_id);
            let (jid, eid) = (id.clone(), execution_id.clone());
            let m = MarkRun {
                error: Some(format!("Cancelled: {reason}")),
                status: Some("cancelled".into()),
                expected_fire_owner: owner.clone(),
                ladder_rung: retry::is_retry_run(&job),
                ..MarkRun::default()
            };
            blocking(&self.store, move |s| -> Result<()> {
                if !s.self_removal_delivery_allowed(&jid) {
                    s.mark_job_run(&jid, &m)?;
                }
                ledger::finish_execution(s, &eid, false, Some(&reason), None, true)?;
                Ok(())
            })
            .await?;
            return Ok(());
        }
        if self.claim_lost(&id, &owner, &lost).await {
            self.record_ownership_lost(&job, &owner, &execution_id)
                .await;
            return Ok(());
        }

        let RunOutcome {
            mut success,
            output,
            final_response,
            mut error,
            ..
        } = outcome.clone();
        let mut agent_declared = false;
        if success
            && !job.get("no_agent").is_some_and(truthy)
            && let Some(marker) = notices::cron_failure_marker_error(&final_response)
        {
            success = false;
            error = Some(marker);
            agent_declared = true;
        }
        let model_unreachable = !success && outcome.model_unreachable && retry::may_flag(&job);
        let storage_busy =
            !success && !model_unreachable && outcome.storage_busy && retry::may_flag(&job);
        if model_unreachable {
            job.insert("_model_unreachable".into(), json!(true));
        }
        if storage_busy {
            job.insert("_session_storage_busy".into(), json!(true));
        }

        // Save output under the fence.
        let fenced = match &owner {
            None => true,
            Some(o) => {
                let (jid, o, out) = (id.clone(), o.clone(), output.clone());

                blocking(&self.store, move |s| -> Result<bool> {
                    let Some((_fence, owns)) = s.fire_claim_fence(&jid, &o)? else {
                        return Ok(false);
                    };
                    if !owns {
                        return Ok(false);
                    }
                    if !s.self_removal_delivery_allowed(&jid) {
                        s.save_job_output(&jid, &out)?;
                    }
                    Ok(true)
                })
                .await?
            }
        };
        if owner.is_none() {
            let (jid, out) = (id.clone(), output.clone());
            blocking(&self.store, move |s| s.save_job_output(&jid, &out)).await?;
        }
        if !fenced {
            self.record_ownership_lost(&job, &owner, &execution_id)
                .await;
            return Ok(());
        }

        // Compose.
        let home = self.store.display_home().to_owned();
        let settings = self.store.settings();
        let runtime_error = if agent_declared {
            String::new()
        } else {
            error.clone().unwrap_or_default()
        };
        let blocked = if success {
            None
        } else {
            blocked_config_text(&runtime_error)
        };
        let (content, silent_alert) = if let Some((silent, reason)) = &blocked {
            (
                notices::blocked_config_notice(&label(&job), reason),
                *silent,
            )
        } else if success {
            (final_response.clone(), false)
        } else if agent_declared {
            let name = text(&job, "name");
            let err = error.clone().unwrap_or_default();
            (
                notices::generic_failure_notice(
                    &home,
                    if name.is_empty() { &id } else { &name },
                    &id,
                    err.trim().trim_end_matches('.'),
                ) + &notices::failure_streak_nudge(&job, settings.failure_nudge_threshold),
                false,
            )
        } else {
            let store = self.store.clone();
            let hold = quota_hold::hold_notice(&job, outcome.quota_hold_seconds, &store);
            (
                notices::summarize_failure(
                    &home,
                    &job,
                    error.as_deref(),
                    outcome.provider_failure_notice.clone(),
                ) + &notices::failure_streak_nudge(&job, settings.failure_nudge_threshold)
                    + &hold,
                false,
            )
        };
        let mut should_deliver = !content.trim().is_empty() && !silent_alert;
        if should_deliver && !success && (model_unreachable || storage_busy) {
            let j = job.clone();
            if blocking(&self.store, move |s| retry::will_retry(&j, s)).await {
                should_deliver = false;
                tracing::info!("Job '{id}': suppressing failure notice — automatic re-run pending");
            }
        }
        if should_deliver && success && notices::is_silence_response(&content) {
            tracing::info!("Job '{id}': agent returned [SILENT] — skipping delivery");
            should_deliver = false;
        }
        if should_deliver && self.claim_lost(&id, &owner, &lost).await {
            should_deliver = false;
            tracing::warn!("Job '{id}': skipping delivery after fire claim ownership loss");
        }

        let mut delivery_error: Option<String> = None;
        let mut unresolved_origin = false;
        if should_deliver {
            let homes = self.hooks.homes();
            unresolved_origin = delivery::origin_unresolved(&job, !success, homes.as_ref());
            let lane =
                delivery::normalize_deliver_value(delivery::delivery_lane_value(&job, !success));
            if !job.get("no_agent").is_some_and(truthy) {
                if !unresolved_origin && lane != "local" {
                    // The queue row IS the send: publish it under the fence, then drain it here
                    // (this process owns the adapters).
                    let (jid, eid, qjob, body, o) = (
                        id.clone(),
                        execution_id.clone(),
                        job.clone(),
                        content.clone(),
                        owner.clone(),
                    );
                    let queued = blocking(
                        &self.store,
                        move |s| -> Result<Option<Map<String, Value>>> {
                            let _fence = match o {
                                Some(o) => match s.fire_claim_fence(&jid, &o)? {
                                    Some((f, true)) => Some(f),
                                    _ => return Ok(None),
                                },
                                None => None,
                            };
                            deliveries::enqueue(s, &eid, &qjob, &body, !success).map(Some)
                        },
                    )
                    .await?;
                    let Some(queued) = queued else {
                        self.record_ownership_lost(&job, &owner, &execution_id)
                            .await;
                        return Ok(());
                    };
                    job.insert(
                        "last_delivery_queued".into(),
                        json!({"canonical": {"status": queued.get("status"), "execution_id": execution_id}}),
                    );
                    self.drain_delivery_queue(Some(execution_id.clone()))
                        .await?;
                }
            } else {
                let fence = match &owner {
                    Some(o) => {
                        let (jid, o) = (id.clone(), o.clone());
                        match blocking(&self.store, move |s| s.fire_claim_fence(&jid, &o)).await? {
                            Some((f, true)) => Some(f),
                            _ => {
                                self.record_ownership_lost(&job, &owner, &execution_id)
                                    .await;
                                return Ok(());
                            }
                        }
                    }
                    None => None,
                };
                delivery_error = self.deliver_result(&mut job, &content, !success).await;
                drop(fence);
            }
        }

        if success && final_response.trim().is_empty() {
            success = false;
            error = Some(EMPTY_RESPONSE_ERROR.into());
        }
        if self.claim_lost(&id, &owner, &lost).await
            && !(should_deliver
                && delivery_error.is_none()
                && job.contains_key("last_delivery_queued"))
            && !(should_deliver
                && job.get("no_agent").is_some_and(truthy)
                && delivery_error.is_none())
        {
            self.record_ownership_lost(&job, &owner, &execution_id)
                .await;
            return Ok(());
        }
        self.finish_completed_run(
            job,
            FinishArgs {
                success,
                error,
                delivery_error,
                should_deliver,
                unresolved_origin,
                blocked_config: blocked.is_some(),
                model_unreachable,
                storage_busy,
                quota_hold_seconds: if success {
                    None
                } else {
                    outcome.quota_hold_seconds
                },
                owner,
                execution_id,
            },
        )
        .await
    }

    /// Crash path: the run raised; deliver the failure notice and record the failed run.
    async fn crash_path(
        &self,
        mut job: Job,
        execution_id: &str,
        owner: &Option<String>,
        lost: &AtomicBool,
        err: String,
    ) -> Result<()> {
        let id = text(&job, "id");
        tracing::error!("Error processing job {id}: {err}");
        let mut delivery_error = None;
        let mut outcome = "suppressed";
        if !self.claim_lost(&id, owner, lost).await {
            let home = self.store.display_home().to_owned();
            let content = notices::summarize_failure(&home, &job, Some(&err), None)
                + &notices::failure_streak_nudge(
                    &job,
                    self.store.settings().failure_nudge_threshold,
                );
            delivery_error = self.deliver_result(&mut job, &content, true).await;
            let homes = self.hooks.homes();
            let lane = delivery::normalize_deliver_value(delivery::delivery_lane_value(&job, true));
            outcome = classify_delivery_outcome(
                delivery_error.as_deref(),
                true,
                delivery_error.is_none() && delivery::origin_unresolved(&job, true, homes.as_ref()),
                &lane,
                false,
                false,
            );
        }
        let m = MarkRun {
            error: Some(err.clone()),
            delivery_error,
            expected_fire_owner: owner.clone(),
            ladder_rung: retry::is_retry_run(&job),
            ..MarkRun::default()
        };
        let eid = execution_id.to_owned();
        blocking(&self.store, move |s| -> Result<()> {
            if !s.self_removal_delivery_allowed(&id)
                && let Err(e) = s.mark_job_run(&id, &m)
            {
                tracing::error!("Failed to record interrupted run for job {id}: {e}");
            }
            ledger::finish_execution(s, &eid, false, Some(&err), Some(outcome), false)?;
            Ok(())
        })
        .await
    }

    /// `finish_completed_run`.
    async fn finish_completed_run(&self, mut job: Job, a: FinishArgs) -> Result<()> {
        let id = text(&job, "id");
        let queued = job
            .get("last_delivery_queued")
            .is_some_and(|v| !v.is_null());
        let homes = self.hooks.homes();
        let lane =
            delivery::normalize_deliver_value(delivery::delivery_lane_value(&job, !a.success));
        let _ = homes;
        let mut status = None;
        if a.success && a.delivery_error.is_none() && a.should_deliver && queued {
            status = Some("delivery_queued".to_owned());
        }
        if a.blocked_config {
            status = Some("blocked_config".to_owned());
        }
        let m = MarkRun {
            success: a.success,
            error: a.error.clone(),
            delivery_error: a.delivery_error.clone(),
            status,
            expected_fire_owner: a.owner.clone(),
            execution_id: (!job.get("no_agent").is_some_and(truthy))
                .then(|| a.execution_id.clone()),
            model_unreachable: a.model_unreachable,
            storage_busy: a.storage_busy,
            ladder_rung: retry::is_retry_run(&job),
            quota_hold_seconds: a.quota_hold_seconds,
            recover_consumed_fire: job.get("_scheduled_instant").is_some_and(truthy),
            silent: a.success && !a.should_deliver,
        };
        let outcome = classify_delivery_outcome(
            a.delivery_error.as_deref(),
            a.should_deliver,
            a.unresolved_origin,
            &lane,
            false,
            queued && a.should_deliver,
        )
        .to_owned();
        if !a.should_deliver && queued {
            job.insert("last_delivery_queued".into(), Value::Null);
        }
        let owner = a.owner.clone();
        let eid = a.execution_id.clone();
        let (success, error) = (a.success, a.error.clone());
        let should_deliver = a.should_deliver;
        blocking(&self.store, move |s| -> Result<()> {
            if !should_deliver && queued {
                let mut u = Map::new();
                u.insert("last_delivery_queued".into(), Value::Null);
                let _ = s.update_job(&id, u);
            }
            let marked = s.self_removal_delivery_allowed(&id) || s.mark_job_run(&id, &m)?;
            if owner.is_some() && !marked {
                ledger::finish_execution(
                    s,
                    &eid,
                    false,
                    Some("Fire claim ownership lost before terminal completion."),
                    None,
                    false,
                )?;
                return Ok(());
            }
            let outcome = if outcome == "queued" {
                deliveries::settled_outcome(s, &eid)
                    .unwrap_or("queued")
                    .to_owned()
            } else {
                outcome
            };
            ledger::finish_execution(s, &eid, success, error.as_deref(), Some(&outcome), false)?;
            if queued {
                deliveries::settle_quietly(s, &id, &eid);
            }
            Ok(())
        })
        .await
    }

    /// The ticker loop: recover abandoned work once, then tick every 60 s until `shutdown`
    /// resolves, keeping `ticker_heartbeat` / `ticker_last_success` / `ticker_last_error` fresh.
    pub async fn run_until(self: Arc<Self>, shutdown: impl Future<Output = ()>) {
        tokio::pin!(shutdown);
        if let Err(e) = blocking(&self.store, ledger::recover_interrupted_executions).await {
            tracing::warn!("Cron startup execution recovery failed: {e}");
        }
        if let Err(e) = self.drain_delivery_queue(None).await {
            tracing::warn!("Cron delivery queue drain failed: {e}");
        }
        loop {
            blocking(&self.store, |s| s.reload_settings()).await;
            let ok = match self.tick(false).await {
                Ok(_) => {
                    blocking(&self.store, |s| s.clear_ticker_error()).await;
                    true
                }
                Err(e) => {
                    let msg = e.to_string();
                    tracing::error!("Cron tick failed: {msg}");
                    blocking(&self.store, move |s| s.record_ticker_error(&msg)).await;
                    false
                }
            };
            blocking(&self.store, move |s| s.record_ticker_heartbeat(ok)).await;
            tokio::select! {
                () = &mut shutdown => break,
                () = tokio::time::sleep(TICKER_INTERVAL) => {}
            }
        }
    }
}

struct FinishArgs {
    success: bool,
    error: Option<String>,
    delivery_error: Option<String>,
    should_deliver: bool,
    unresolved_origin: bool,
    blocked_config: bool,
    model_unreachable: bool,
    storage_busy: bool,
    quota_hold_seconds: Option<f64>,
    owner: Option<String>,
    execution_id: String,
}

/// `_classify_delivery_outcome`.
pub fn classify_delivery_outcome(
    delivery_error: Option<&str>,
    should_deliver: bool,
    unresolved_origin: bool,
    normalized_deliver: &str,
    incident_acked: bool,
    delivery_queued: bool,
) -> &'static str {
    if delivery_error.is_some_and(|e| !e.is_empty()) {
        "failed"
    } else if should_deliver && delivery_queued {
        "queued"
    } else if should_deliver && unresolved_origin {
        "not_configured"
    } else if should_deliver && normalized_deliver != "local" {
        "delivered"
    } else if incident_acked {
        "suppressed_acked"
    } else {
        "suppressed"
    }
}
