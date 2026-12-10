//! Shared fixtures: a temp Hermes home, a hand-moved clock and fake run/delivery hooks.
#![allow(dead_code)]

use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, TimeZone, Utc};
use chrono_tz::Tz;
use hermes_cron::delivery::HomeChannels;
use hermes_cron::scheduler::{BoxFuture, RunContext};
use hermes_cron::{
    CronHooks, CronSettings, CronStore, DeliveryRequest, Job, RunOutcome, Scheduler,
};
use serde_json::Value;

#[derive(Clone)]
pub struct TestClock(pub Arc<Mutex<DateTime<Utc>>>);

impl TestClock {
    pub fn at(t: DateTime<Utc>) -> Self {
        TestClock(Arc::new(Mutex::new(t)))
    }
    pub fn now(&self) -> DateTime<Utc> {
        *self.0.lock().unwrap()
    }
    pub fn set(&self, t: DateTime<Utc>) {
        *self.0.lock().unwrap() = t;
    }
    pub fn advance(&self, d: Duration) {
        let n = self.now() + d;
        self.set(n);
    }
}

/// 2026-10-<day> <hour>:<minute> UTC (the Go port's `at`).
pub fn at(day: u32, hour: u32, minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, day, hour, minute, 0)
        .unwrap()
}

pub struct Home {
    pub dir: tempfile::TempDir,
    pub clock: TestClock,
    pub store: Arc<CronStore>,
}

pub fn home_in(zone: &str, now: DateTime<Utc>) -> Home {
    home_with(zone, now, CronSettings::default())
}

pub fn home_with(zone: &str, now: DateTime<Utc>, settings: CronSettings) -> Home {
    let dir = tempfile::tempdir().unwrap();
    let clock = TestClock::at(now);
    let c = clock.clone();
    let tz: Option<Tz> = zone.parse().ok();
    let store = Arc::new(CronStore::with_clock(
        dir.path(),
        hermes_cron::clock::Clock::with_now(tz, move || c.now()),
        settings,
    ));
    Home { dir, clock, store }
}

pub fn utc_home(now: DateTime<Utc>) -> Home {
    home_in("UTC", now)
}

pub fn find(store: &CronStore, id: &str) -> Option<Job> {
    store
        .load_jobs()
        .unwrap()
        .into_iter()
        .find(|j| j.get("id").and_then(Value::as_str) == Some(id))
}

pub fn s<'a>(job: &'a Job, k: &str) -> Option<&'a str> {
    job.get(k).and_then(Value::as_str)
}

pub struct NoHomes;
impl HomeChannels for NoHomes {
    fn home_chat(&self, _: &str) -> Option<String> {
        None
    }
    fn home_thread(&self, _: &str) -> Option<String> {
        None
    }
}

type RunFn = dyn Fn(&Job, &CronStore) -> RunOutcome + Send + Sync;

/// Fake gateway: records runs and deliveries; `run` decides the outcome.
pub struct FakeHooks {
    pub store: Arc<CronStore>,
    pub runs: Mutex<Vec<String>>,
    pub delivered: Mutex<Vec<DeliveryRequest>>,
    pub run: Box<RunFn>,
    pub delivery_error: Mutex<Option<String>>,
}

impl FakeHooks {
    pub fn new(
        store: Arc<CronStore>,
        run: impl Fn(&Job, &CronStore) -> RunOutcome + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(FakeHooks {
            store,
            runs: Mutex::new(Vec::new()),
            delivered: Mutex::new(Vec::new()),
            run: Box::new(run),
            delivery_error: Mutex::new(None),
        })
    }
    pub fn ok(store: Arc<CronStore>) -> Arc<Self> {
        Self::new(store, |job, _| ok_outcome(job))
    }
    pub fn runs(&self) -> Vec<String> {
        self.runs.lock().unwrap().clone()
    }
}

pub fn ok_outcome(job: &Job) -> RunOutcome {
    let name = job.get("name").and_then(Value::as_str).unwrap_or("");
    RunOutcome {
        success: true,
        output: format!("# Cron Job: {name}\n\nok\n"),
        final_response: "ok".into(),
        ..RunOutcome::default()
    }
}

pub fn failed_outcome(error: &str) -> RunOutcome {
    RunOutcome {
        success: false,
        output: "## Error\n\nboom\n".into(),
        error: Some(error.into()),
        ..RunOutcome::default()
    }
}

impl CronHooks for FakeHooks {
    fn run_job(&self, job: Job, _ctx: RunContext) -> BoxFuture<RunOutcome> {
        self.runs
            .lock()
            .unwrap()
            .push(job["id"].as_str().unwrap().to_owned());
        let out = (self.run)(&job, &self.store);
        Box::pin(async move { out })
    }
    fn deliver(&self, req: DeliveryRequest) -> BoxFuture<Option<String>> {
        self.delivered.lock().unwrap().push(req);
        let err = self.delivery_error.lock().unwrap().clone();
        Box::pin(async move { err })
    }
    fn homes(&self) -> Arc<dyn HomeChannels> {
        Arc::new(NoHomes)
    }
}

pub fn scheduler(hooks: &Arc<FakeHooks>) -> Arc<Scheduler<FakeHooks>> {
    Scheduler::new(hooks.store.clone(), hooks.clone())
}
