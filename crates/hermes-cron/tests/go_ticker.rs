//! Translation of the Go port's `internal/cron/ticker_test.go` against [`Scheduler`].

mod common;

use std::sync::Arc;

use chrono::Duration;
use common::*;
use hermes_cron::{CreateJob, CronSettings};
use serde_json::{Value, json};

fn add(h: &Home, name: &str, schedule: &str, repeat: Value) -> String {
    h.store
        .create_job(CreateJob {
            name: (!name.is_empty()).then(|| name.to_owned()),
            schedule: schedule.into(),
            prompt: Some("report".into()),
            repeat,
            ..CreateJob::default()
        })
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tick_fires_once_per_slot() {
    let h = utc_home(at(24, 8, 0));
    let id = add(&h, "nightly", "30m", Value::Null);
    assert_eq!(
        s(&find(&h.store, &id).unwrap(), "next_run_at"),
        Some("2026-10-24T08:30:00+00:00")
    );
    let seen = Arc::new(std::sync::Mutex::new(None));
    let seen2 = seen.clone();
    let hooks = FakeHooks::new(h.store.clone(), move |job, store| {
        let persisted = store
            .load_jobs()
            .unwrap()
            .into_iter()
            .find(|j| j["id"] == job["id"])
            .unwrap();
        *seen2.lock().unwrap() = Some((
            persisted["next_run_at"].clone(),
            persisted["last_run_at"].clone(),
        ));
        ok_outcome(job)
    });
    let sched = scheduler(&hooks);
    assert_eq!(sched.tick(true).await.unwrap(), 0);
    h.clock.advance(Duration::minutes(31));
    assert_eq!(sched.tick(true).await.unwrap(), 1);
    assert_eq!(hooks.runs().len(), 1);
    // At dispatch the advance is already persisted (at-most-once across a mid-run crash).
    assert_eq!(
        *seen.lock().unwrap(),
        Some((json!("2026-10-24T09:01:00+00:00"), Value::Null))
    );
    let got = find(&h.store, &id).unwrap();
    assert_eq!(s(&got, "last_status"), Some("ok"));
    assert_eq!(s(&got, "last_run_at"), Some("2026-10-24T08:31:00+00:00"));
    assert_eq!(got["failure_streak"], 0);
    assert_eq!(s(&got, "next_run_at"), Some("2026-10-24T09:01:00+00:00"));
    assert_eq!(got["repeat"]["completed"], 1);
    assert_eq!(sched.tick(true).await.unwrap(), 0);
    assert_eq!(hooks.runs().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tick_lock_serializes_tickers() {
    let h = utc_home(at(24, 8, 0));
    let id = add(&h, "", "1m", Value::Null);
    h.clock.advance(Duration::minutes(2));
    let hooks = FakeHooks::ok(h.store.clone());
    let sched = scheduler(&hooks);
    // upstream drift: the tick lock is a flock on cron/.tick.lock (scheduler.py:3945), not a
    // stale-after-10-minutes PID file: a held lock skips the tick, a released one never blocks.
    let held = hermes_cron::scheduler::acquire_tick_lock(&h.store)
        .unwrap()
        .unwrap();
    assert_eq!(sched.tick(true).await.unwrap(), 0);
    assert!(hooks.runs().is_empty());
    drop(held);
    assert_eq!(sched.tick(true).await.unwrap(), 1);
    assert_eq!(s(&find(&h.store, &id).unwrap(), "last_status"), Some("ok"));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tick_failure_bookkeeping() {
    let h = utc_home(at(24, 8, 0));
    let id = add(&h, "", "30m", Value::Null);
    h.clock.advance(Duration::minutes(30));
    let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let f = fail.clone();
    let hooks = FakeHooks::new(h.store.clone(), move |job, _| {
        if f.load(std::sync::atomic::Ordering::SeqCst) {
            failed_outcome("provider down")
        } else {
            ok_outcome(job)
        }
    });
    let sched = scheduler(&hooks);
    assert_eq!(sched.tick(true).await.unwrap(), 1);
    let got = find(&h.store, &id).unwrap();
    assert_eq!(s(&got, "last_status"), Some("error"));
    assert_eq!(s(&got, "last_error"), Some("provider down"));
    assert_eq!(got["failure_streak"], 1);
    assert!(
        s(&got["last_failure"].as_object().unwrap().clone(), "detail")
            .unwrap()
            .contains("provider down")
    );
    let docs = std::fs::read_dir(h.store.job_output_dir(&id).unwrap())
        .unwrap()
        .count();
    assert_eq!(docs, 1, "the failed run still leaves a transcript");

    fail.store(false, std::sync::atomic::Ordering::SeqCst);
    h.clock.advance(Duration::minutes(30));
    assert_eq!(sched.tick(true).await.unwrap(), 1);
    let got = find(&h.store, &id).unwrap();
    assert_eq!(s(&got, "last_status"), Some("ok"));
    assert_eq!(got["failure_streak"], 0);
    assert!(got["last_error"].is_null());
    assert!(
        got["last_failure"].is_object(),
        "last_failure survives a later success"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tick_retires_expired_one_shot() {
    let h = utc_home(at(24, 8, 0));
    let id = add(&h, "", "2026-10-24T08:00:00Z", Value::Null);
    assert_eq!(
        s(&find(&h.store, &id).unwrap(), "next_run_at"),
        Some("2026-10-24T08:00:00+00:00")
    );
    let hooks = FakeHooks::ok(h.store.clone());
    let sched = scheduler(&hooks);
    h.clock.advance(Duration::hours(1));
    assert_eq!(sched.tick(true).await.unwrap(), 0);
    assert!(hooks.runs().is_empty());
    // upstream drift: missed_runs.retire_expired_oneshot removes the record (with a diagnostic
    // and a `missed ×1` ledger row) instead of keeping a completed one.
    assert!(find(&h.store, &id).is_none());
    let rows = hermes_cron::ledger::list_executions(&h.store, Some(&id), 10, None).unwrap();
    assert_eq!(rows[0]["status"], "missed");
    assert!(
        rows[0]["error"]
            .as_str()
            .unwrap()
            .starts_with("missed \u{d7}1")
    );

    let h2 = utc_home(at(24, 8, 0));
    add(&h2, "", "2026-10-24T08:00:00Z", Value::Null);
    let hooks2 = FakeHooks::ok(h2.store.clone());
    h2.clock.advance(Duration::seconds(90));
    assert_eq!(scheduler(&hooks2).tick(true).await.unwrap(), 1);
    assert_eq!(hooks2.runs().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tick_stops_at_repeat_limit() {
    let h = utc_home(at(24, 8, 0));
    let id = add(&h, "", "1m", json!(1));
    let hooks = FakeHooks::ok(h.store.clone());
    let sched = scheduler(&hooks);
    h.clock.advance(Duration::minutes(1));
    assert_eq!(sched.tick(true).await.unwrap(), 1);
    let got = find(&h.store, &id).unwrap();
    assert_eq!(
        (s(&got, "state"), &got["enabled"], &got["next_run_at"]),
        (Some("completed"), &json!(false), &Value::Null)
    );
    h.clock.advance(Duration::hours(1));
    assert_eq!(sched.tick(true).await.unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tick_catch_up_fires_missed_recurring_once() {
    let h = utc_home(at(24, 8, 0));
    let id = add(&h, "", "30m", Value::Null);
    let hooks = FakeHooks::ok(h.store.clone());
    h.clock.advance(Duration::hours(6));
    assert_eq!(scheduler(&hooks).tick(true).await.unwrap(), 1);
    let got = find(&h.store, &id).unwrap();
    assert_eq!(got["repeat"]["completed"], 1);
    assert_eq!(s(&got, "next_run_at"), Some("2026-10-24T14:30:00+00:00"));
    // The collapsed slots are booked as one `missed ×N` row.
    let rows = hermes_cron::ledger::list_executions(&h.store, Some(&id), 10, None).unwrap();
    assert!(rows.iter().any(|r| r["status"] == "missed"));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tick_output_retention() {
    let h = home_with(
        "UTC",
        at(24, 8, 0),
        CronSettings {
            output_retention: 3,
            ..CronSettings::default()
        },
    );
    let id = add(&h, "", "1m", Value::Null);
    let dir = h.store.job_output_dir(&id).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    for name in [
        "2026-10-20_08-00-00.md",
        "2026-10-21_08-00-00.md",
        "2026-10-22_08-00-00.md",
        "2026-10-23_08-00-00.md",
        "2026-10-24_07-00-00.md",
    ] {
        std::fs::write(dir.join(name), "old\n").unwrap();
    }
    h.clock.advance(Duration::minutes(2));
    let hooks = FakeHooks::ok(h.store.clone());
    assert_eq!(scheduler(&hooks).tick(true).await.unwrap(), 1);
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 3);
    assert!(dir.join("2026-10-24_08-02-00.md").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_run_now_ignores_schedule() {
    let h = utc_home(at(24, 8, 0));
    let id = add(&h, "nightly", "0 9 * * *", Value::Null);
    let hooks = FakeHooks::ok(h.store.clone());
    let sched = scheduler(&hooks);
    assert!(sched.run_now(&id, None).await.unwrap().ran);
    assert_eq!(hooks.runs().len(), 1);
    let got = find(&h.store, &id).unwrap();
    assert_eq!(s(&got, "last_status"), Some("ok"));
    // upstream drift: a run-now is an extra fire (cron/extra_fire.py); the pending 09:00 slot stays.
    assert_eq!(s(&got, "next_run_at"), Some("2026-10-24T09:00:00+00:00"));
    assert!(!sched.run_now("missing", None).await.unwrap().ran);
}

#[test]
fn test_save_output_path_and_prune() {
    let h = home_with(
        "UTC",
        at(24, 8, 0),
        CronSettings {
            output_retention: 2,
            ..CronSettings::default()
        },
    );
    let path = h.store.save_job_output("job1", "# doc\n").unwrap();
    assert_eq!(
        path,
        h.store
            .cron_dir()
            .join("output/job1/2026-10-24_08-00-00.md")
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "# doc\n");
    let dir = h.store.job_output_dir("job1").unwrap();
    for name in [
        "2026-10-23_08-00-00.md",
        "2026-10-23_09-00-00.md",
        "2026-10-23_10-00-00.md",
    ] {
        std::fs::write(dir.join(name), "# old\n").unwrap();
    }
    assert_eq!(hermes_cron::store::prune_job_output(&dir, 2), 2);
    assert_eq!(hermes_cron::store::prune_job_output(&dir, 0), 0);
    assert!(h.store.job_output_dir("../escape").is_err());
}
