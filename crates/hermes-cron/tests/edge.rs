//! Own edge tests: lock contention, retention, unknown-key preservation, DST, delivery, parallelism.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration as StdDuration;

use chrono::Duration;
use common::*;
use hermes_cron::schedule::compute_next_run;
use hermes_cron::scheduler::RunOutcome;
use hermes_cron::{CreateJob, CronSettings, MarkRun};
use serde_json::{Map, Value, json};

fn add(h: &Home, schedule: &str, f: impl FnOnce(&mut CreateJob)) -> String {
    let mut o = CreateJob {
        schedule: schedule.into(),
        prompt: Some("report".into()),
        ..CreateJob::default()
    };
    f(&mut o);
    h.store.create_job(o).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_tickers_fire_each_slot_once() {
    let h = utc_home(at(24, 8, 0));
    let id = add(&h, "1m", |_| {});
    h.clock.advance(Duration::minutes(2));
    let hooks = FakeHooks::new(h.store.clone(), |job, _| {
        std::thread::sleep(StdDuration::from_millis(50));
        ok_outcome(job)
    });
    // Two schedulers on two store handles of one home: flock + fire claim admit one run.
    let other = Arc::new(hermes_cron::CronStore::with_clock(
        h.dir.path(),
        h.store.clock().clone(),
        CronSettings::default(),
    ));
    let hooks2 = FakeHooks::new(other.clone(), |job, _| ok_outcome(job));
    let (s1, s2) = (scheduler(&hooks), scheduler(&hooks2));
    let (a, b) = tokio::join!(s1.tick(true), s2.tick(true));
    assert_eq!(a.unwrap() + b.unwrap(), 1);
    assert_eq!(hooks.runs().len() + hooks2.runs().len(), 1);
    assert_eq!(find(&h.store, &id).unwrap()["repeat"]["completed"], 1);
}

#[test]
fn concurrent_creates_never_drop_a_job() {
    let h = utc_home(at(24, 8, 0));
    let store = h.store.clone();
    let handles: Vec<_> = (0..8)
        .map(|i| {
            let s = store.clone();
            std::thread::spawn(move || {
                s.create_job(CreateJob {
                    schedule: "1h".into(),
                    prompt: Some(format!("p{i}")),
                    ..CreateJob::default()
                })
                .unwrap();
            })
        })
        .collect();
    for t in handles {
        t.join().unwrap();
    }
    assert_eq!(h.store.load_jobs().unwrap().len(), 8);
}

#[test]
fn jobs_lock_is_a_cross_process_flock() {
    let h = utc_home(at(24, 8, 0));
    std::fs::create_dir_all(h.store.cron_dir()).unwrap();
    // A foreign holder (another process's open file description) of `.jobs.lock`.
    let foreign = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .read(true)
        .open(h.store.cron_dir().join(".jobs.lock"))
        .unwrap();
    foreign.lock().unwrap();
    let s = h.store.clone();
    let writer = std::thread::spawn(move || {
        let started = std::time::Instant::now();
        s.create_job(CreateJob {
            schedule: "1h".into(),
            prompt: Some("p".into()),
            ..CreateJob::default()
        })
        .unwrap();
        started.elapsed()
    });
    std::thread::sleep(StdDuration::from_millis(400));
    assert!(
        !h.store.cron_dir().join("jobs.json").exists(),
        "writer must wait for the flock"
    );
    foreign.unlock().unwrap();
    assert!(writer.join().unwrap() >= StdDuration::from_millis(400));
    assert_eq!(h.store.load_jobs().unwrap().len(), 1);
}

#[test]
fn fire_fence_serializes_mark_job_run() {
    let h = utc_home(at(24, 8, 0));
    let id = add(&h, "1h", |_| {});
    let fence = h.store.fire_fence(&id).unwrap();
    let (s, jid) = (h.store.clone(), id.clone());
    let t = std::thread::spawn(move || {
        s.mark_job_run(
            &jid,
            &MarkRun {
                success: true,
                ..MarkRun::default()
            },
        )
        .unwrap()
    });
    std::thread::sleep(StdDuration::from_millis(300));
    assert!(
        find(&h.store, &id).unwrap()["last_status"].is_null(),
        "mark waits on the fence"
    );
    drop(fence);
    assert!(t.join().unwrap());
    assert_eq!(find(&h.store, &id).unwrap()["last_status"], "ok");
}

#[test]
fn completed_oneshot_retention() {
    let h = utc_home(at(24, 8, 0));
    let old = add(&h, "in 1m", |_| {});
    let fresh = add(&h, "in 1m", |_| {});
    let mut jobs = h.store.load_jobs().unwrap();
    for j in &mut jobs {
        j.insert("state".into(), json!("completed"));
        j.insert("enabled".into(), json!(false));
        let last = if j["id"] == old.as_str() {
            "2026-10-16T08:00:00+00:00"
        } else {
            "2026-10-20T08:00:00+00:00"
        };
        j.insert("last_run_at".into(), json!(last));
    }
    h.store.save_jobs(jobs, &[], true).unwrap();
    h.store.get_due_jobs().unwrap();
    assert!(find(&h.store, &old).is_none(), "past the 7-day retention");
    assert!(find(&h.store, &fresh).is_some());
    h.store.set_settings(CronSettings {
        completed_retention_days: 0.0,
        ..CronSettings::default()
    });
    h.clock.advance(Duration::days(30));
    h.store.get_due_jobs().unwrap();
    assert!(
        find(&h.store, &fresh).is_some(),
        "non-positive retention keeps records forever"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_keys_survive_every_rewrite() {
    let h = utc_home(at(24, 8, 0));
    let id = add(&h, "30m", |_| {});
    let mut jobs = h.store.load_jobs().unwrap();
    jobs[0].insert(
        "x_future_field".into(),
        json!({"nested": [1, 2, {"k": "é"}]}),
    );
    h.store.save_jobs(jobs, &[], false).unwrap();
    h.clock.advance(Duration::minutes(31));
    let hooks = FakeHooks::ok(h.store.clone());
    scheduler(&hooks).tick(true).await.unwrap();
    let mut u = Map::new();
    u.insert("prompt".into(), json!("new"));
    h.store.update_job(&id, u).unwrap();
    h.store.pause_job(&id, Some("x"), false).unwrap();
    h.store.resume_job(&id).unwrap();
    assert_eq!(
        find(&h.store, &id).unwrap()["x_future_field"],
        json!({"nested": [1, 2, {"k": "é"}]})
    );
    assert!(
        std::fs::read_to_string(h.store.jobs_file())
            .unwrap()
            .contains("\"k\": \"é\""),
        "ensure_ascii=False"
    );
}

#[test]
fn dst_gap_and_fold_follow_python_zoneinfo() {
    let h = home_in("Europe/Berlin", at(1, 0, 0));
    let c = h.store.clock();
    let s = json!({"kind": "cron", "expr": "30 2 * * *"});
    // Spring forward 2026-03-29: 02:30 does not exist; fold=0 renders with the pre-gap offset.
    assert_eq!(
        compute_next_run(&s, Some("2026-03-28T02:30:00+01:00"), None, c).as_deref(),
        Some("2026-03-29T02:30:00+01:00")
    );
    // Fall back 2026-10-25: the first (CEST) occurrence of 02:30.
    assert_eq!(
        compute_next_run(&s, Some("2026-10-24T02:30:00+02:00"), None, c).as_deref(),
        Some("2026-10-25T02:30:00+02:00")
    );
    // From inside the second occurrence the next run is strictly later (next day).
    assert_eq!(
        compute_next_run(&s, Some("2026-10-25T02:40:00+01:00"), None, c).as_deref(),
        Some("2026-10-26T02:30:00+01:00")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_output_is_queued_delivered_and_settled() {
    let h = utc_home(at(24, 8, 0));
    let id = add(&h, "30m", |o| o.deliver = Some("telegram:-100:5".into()));
    h.clock.advance(Duration::minutes(30));
    let hooks = FakeHooks::ok(h.store.clone());
    scheduler(&hooks).tick(true).await.unwrap();
    let sent = hooks.delivered.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].targets[0]["chat_id"], "-100");
    assert_eq!(sent[0].targets[0]["thread_id"], "5");
    assert!(
        sent[0]
            .content
            .starts_with("Cronjob Response: report\n(job_id: ")
    );
    let job = find(&h.store, &id).unwrap();
    assert_eq!(job["last_status"], "ok", "delivery_queued settles to ok");
    let row = hermes_cron::ledger::latest_execution(&h.store, &id)
        .unwrap()
        .unwrap();
    assert_eq!(
        (row["status"].clone(), row["delivery_outcome"].clone()),
        (json!("completed"), json!("delivered"))
    );
    let eid = row["id"].as_str().unwrap();
    assert_eq!(
        hermes_cron::deliveries::get_status(&h.store, eid)
            .unwrap()
            .unwrap()["status"],
        "delivered"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn refused_delivery_records_delivery_failed() {
    let h = utc_home(at(24, 8, 0));
    let id = add(&h, "30m", |o| {
        o.deliver = Some("discord:42".into());
        o.wrap_response = json!(false);
    });
    h.clock.advance(Duration::minutes(30));
    let hooks = FakeHooks::ok(h.store.clone());
    *hooks.delivery_error.lock().unwrap() = Some("403 Forbidden".into());
    scheduler(&hooks).tick(true).await.unwrap();
    assert_eq!(hooks.delivered.lock().unwrap()[0].content, "ok");
    let job = find(&h.store, &id).unwrap();
    assert_eq!(
        (
            job["last_status"].clone(),
            job["last_delivery_error"].clone()
        ),
        (json!("delivery_failed"), json!("403 Forbidden"))
    );
    assert_eq!(job["failure_streak"], 0);
    let row = hermes_cron::ledger::latest_execution(&h.store, &id)
        .unwrap()
        .unwrap();
    assert_eq!(row["delivery_outcome"], "failed");
}

#[tokio::test(flavor = "multi_thread")]
async fn silent_runs_and_failure_lanes() {
    let h = utc_home(at(24, 8, 0));
    let quiet = add(&h, "30m", |o| o.deliver = Some("telegram:1".into()));
    let failing = add(&h, "30m", |o| o.deliver = Some("telegram:2".into()));
    let muted = add(&h, "30m", |o| {
        o.deliver = Some("telegram:3".into());
        o.failure_deliver = json!("local");
    });
    let (fid, mid) = (failing.clone(), muted.clone());
    let hooks = FakeHooks::new(h.store.clone(), move |job, _| {
        if job["id"] == fid.as_str() || job["id"] == mid.as_str() {
            failed_outcome("Script exited with code 2: secret-token")
        } else {
            RunOutcome {
                success: true,
                output: "doc".into(),
                final_response: "[SILENT] nothing new".into(),
                ..RunOutcome::default()
            }
        }
    });
    h.clock.advance(Duration::minutes(30));
    scheduler(&hooks).tick(true).await.unwrap();
    let sent = hooks.delivered.lock().unwrap().clone();
    assert_eq!(
        sent.len(),
        1,
        "silence and failure_deliver: local deliver nothing"
    );
    assert!(sent[0].for_failure);
    assert_eq!(sent[0].targets[0]["chat_id"], "2");
    assert!(
        sent[0].content.contains("⚠️ Cron 'report' failed:")
            && !sent[0].content.contains("secret-token")
    );
    let q = find(&h.store, &quiet).unwrap();
    assert_eq!(
        (q["last_status"].clone(), q["last_run_silent"].clone()),
        (json!("ok"), json!(true))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn max_parallel_jobs_bounds_concurrency() {
    let h = home_with(
        "UTC",
        at(24, 8, 0),
        CronSettings {
            max_parallel_jobs: Some(1),
            ..CronSettings::default()
        },
    );
    for _ in 0..3 {
        add(&h, "30m", |_| {});
    }
    let (cur, max) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (c2, m2) = (cur.clone(), max.clone());
    let hooks = FakeHooks::new(h.store.clone(), move |job, _| {
        let n = c2.fetch_add(1, Ordering::SeqCst) + 1;
        m2.fetch_max(n, Ordering::SeqCst);
        std::thread::sleep(StdDuration::from_millis(40));
        c2.fetch_sub(1, Ordering::SeqCst);
        ok_outcome(job)
    });
    h.clock.advance(Duration::minutes(30));
    assert_eq!(scheduler(&hooks).tick(true).await.unwrap(), 3);
    assert_eq!(hooks.runs().len(), 3);
    assert_eq!(max.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn operator_cancel_books_cancelled_without_failure_streak() {
    let h = utc_home(at(24, 8, 0));
    let id = add(&h, "30m", |_| {});
    let hooks = FakeHooks::new(h.store.clone(), |job, store| {
        let r = store
            .cancel_job_run(job["id"].as_str().unwrap(), Some("operator said stop"))
            .unwrap();
        assert!(r.cancelled);
        ok_outcome(job)
    });
    h.clock.advance(Duration::minutes(30));
    scheduler(&hooks).tick(true).await.unwrap();
    let job = find(&h.store, &id).unwrap();
    assert_eq!(job["last_status"], "cancelled");
    assert_eq!(job["failure_streak"], 0);
    let row = hermes_cron::ledger::latest_execution(&h.store, &id)
        .unwrap()
        .unwrap();
    assert_eq!(
        (row["status"].clone(), row["error"].clone()),
        (json!("cancelled"), json!("operator said stop"))
    );
    assert!(
        !h.store
            .cron_dir()
            .join("cancels")
            .join(format!("{}.cancel", row["id"].as_str().unwrap()))
            .exists()
    );
}

#[test]
fn unclaimed_pending_slot_is_restored_once() {
    let h = utc_home(at(24, 8, 0));
    let id = add(&h, "30m", |_| {});
    h.clock.advance(Duration::minutes(31));
    let due = h.store.get_due_jobs().unwrap();
    assert_eq!(due.len(), 1);
    h.store
        .advance_next_runs(std::slice::from_ref(&id))
        .unwrap();
    // The process "died" before claiming: the next scan restores the 08:30 slot and fires it.
    let rec = find(&h.store, &id).unwrap();
    assert_eq!(
        rec["pending_slot"]["scheduled_at"],
        "2026-10-24T08:30:00+00:00"
    );
    let again = h.store.get_due_jobs().unwrap();
    assert_eq!(again.len(), 1);
    assert_eq!(again[0]["_scheduled_instant"], "2026-10-24T08:30:00+00:00");
}

#[test]
fn quota_hold_parks_past_the_window() {
    let h = utc_home(at(24, 8, 0));
    let id = add(&h, "every 1h", |_| {});
    h.store
        .mark_job_run(
            &id,
            &MarkRun {
                success: false,
                error: Some("429".into()),
                quota_hold_seconds: Some(3.0 * 3600.0),
                ..MarkRun::default()
            },
        )
        .unwrap();
    let job = find(&h.store, &id).unwrap();
    assert_eq!(job["next_run_at"], "2026-10-24T11:01:00+00:00");
    assert_eq!(job["quota_hold_until"], job["next_run_at"]);
    h.store
        .mark_job_run(
            &id,
            &MarkRun {
                success: true,
                ..MarkRun::default()
            },
        )
        .unwrap();
    assert!(
        !find(&h.store, &id)
            .unwrap()
            .contains_key("quota_hold_until")
    );
    let notice = hermes_cron::policy::quota_hold::hold_notice(&job, Some(3600.0), &h.store);
    assert!(notice.contains("closed for about 1.0h") && notice.contains("2026-10-24 09:01 UTC"));
}

#[test]
fn unreachable_model_gets_the_bounded_rerun_ladder() {
    let h = utc_home(at(24, 8, 0));
    let id = add(&h, "every 6h", |_| {});
    let m = MarkRun {
        success: false,
        error: Some("dns".into()),
        model_unreachable: true,
        ..MarkRun::default()
    };
    h.store.mark_job_run(&id, &m).unwrap();
    let job = find(&h.store, &id).unwrap();
    assert_eq!(job["next_run_at"], "2026-10-24T08:05:00+00:00");
    assert_eq!(job["unreachable_retry"]["attempt"], 1);
    h.store
        .mark_job_run(
            &id,
            &MarkRun {
                success: true,
                ..MarkRun::default()
            },
        )
        .unwrap();
    assert!(
        !find(&h.store, &id)
            .unwrap()
            .contains_key("unreachable_retry")
    );
}

#[test]
fn corrupt_store_is_refused_not_overwritten() {
    let h = utc_home(at(24, 8, 0));
    std::fs::create_dir_all(h.store.cron_dir()).unwrap();
    std::fs::write(h.store.jobs_file(), "{not json").unwrap();
    assert!(
        h.store
            .load_jobs()
            .unwrap_err()
            .to_string()
            .starts_with("Cron database corrupted and unrepairable:")
    );
    assert_eq!(
        std::fs::read_to_string(h.store.jobs_file()).unwrap(),
        "{not json"
    );
    // A bare list and an id-keyed map are auto-repaired.
    std::fs::write(
        h.store.jobs_file(),
        "\u{feff}[{\"id\": \"a\", \"repeat\": {\"completed\": -3}}, 5]",
    )
    .unwrap();
    let jobs = h.store.load_jobs().unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0]["repeat"]["completed"], 0);
    let disk: Value =
        serde_json::from_str(&std::fs::read_to_string(h.store.jobs_file()).unwrap()).unwrap();
    assert!(disk["jobs"].is_array());
    std::fs::write(
        h.store.jobs_file(),
        "{\"jobs\": {\"k1\": {\"name\": \"x\"}, \"bad\": 3}}",
    )
    .unwrap();
    assert_eq!(h.store.load_jobs().unwrap()[0]["id"], "k1");
}
