//! Logical translations of upstream `tests/cron/*` contract tests @ pin (file named per test).

mod common;

use chrono::{DateTime, Duration, TimeZone, Utc};
use chrono_tz::Tz;
use common::*;
use hermes_cron::clock::{PyDateTime, fromisoformat, isoformat};
use hermes_cron::jobs::ClaimOpts;
use hermes_cron::policy::retry;
use hermes_cron::schedule::{compute_next_run, parse_schedule};
use hermes_cron::{CreateJob, CronSettings, MarkRun};
use serde_json::{Map, Value, json};

fn aware(s: &str) -> chrono::DateTime<chrono::FixedOffset> {
    match fromisoformat(s).unwrap() {
        PyDateTime::Aware(a) => a,
        PyDateTime::Naive(_) => panic!("naive {s}"),
    }
}

fn local<T: TimeZone>(tz: &T, y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
    tz.with_ymd_and_hms(y, mo, d, h, mi, 0)
        .earliest()
        .unwrap()
        .with_timezone(&Utc)
}

fn job_with(h: &Home, schedule: &str, f: impl FnOnce(&mut CreateJob)) -> String {
    let mut o = CreateJob {
        schedule: schedule.into(),
        prompt: Some("probe".into()),
        ..CreateJob::default()
    };
    f(&mut o);
    h.store.create_job(o).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn set_field(h: &Home, id: &str, key: &str, v: Value) {
    let mut jobs = h.store.load_jobs().unwrap();
    for j in &mut jobs {
        if j["id"] == id {
            j.insert(key.into(), v.clone());
        }
    }
    h.store.save_jobs(jobs, &[], true).unwrap();
}

fn due_ids(h: &Home) -> Vec<String> {
    h.store
        .get_due_jobs()
        .unwrap()
        .iter()
        .map(|j| j["id"].as_str().unwrap().to_owned())
        .collect()
}

// --- test_compute_next_run_dst.py ---

#[test]
fn compute_next_run_dst_transition_days_fire_at_9am_local() {
    let tor: Tz = "America/Toronto".parse().unwrap();
    let h = home_in("America/Toronto", at(1, 0, 0));
    let morning = json!({"kind": "cron", "expr": "0 9 * * *"});
    for last in ["2026-03-07T09:00:00-05:00", "2026-10-31T09:00:00-04:00"] {
        let next = aware(&compute_next_run(&morning, Some(last), None, h.store.clock()).unwrap());
        let wall = next.with_timezone(&tor);
        assert_eq!((wall.format("%H:%M").to_string()), "09:00", "{last}");
    }
}

#[test]
fn compute_next_run_full_year_walk_never_drifts() {
    let tor: Tz = "America/Toronto".parse().unwrap();
    let h = home_in("America/Toronto", at(1, 0, 0));
    let morning = json!({"kind": "cron", "expr": "0 9 * * *"});
    let mut last = isoformat(
        &tor.with_ymd_and_hms(2026, 1, 1, 9, 0, 0)
            .unwrap()
            .fixed_offset(),
    );
    for _ in 0..365 {
        let next = compute_next_run(&morning, Some(&last), None, h.store.clock()).unwrap();
        assert_eq!(
            aware(&next).with_timezone(&tor).format("%H:%M").to_string(),
            "09:00",
            "drift at {last}"
        );
        last = next;
    }
}

#[test]
fn compute_next_run_fall_back_strictly_after() {
    let tor: Tz = "America/Toronto".parse().unwrap();
    let h = home_in("America/Toronto", at(1, 0, 0));
    // 01:15 EST (second occurrence) and 01:59 EDT (last first-pass minute).
    for (base, expr, hm) in [
        ("2026-11-01T01:15:00-05:00", "30 1 * * *", Some("01:30")),
        ("2026-11-01T01:59:00-04:00", "* * * * *", None),
    ] {
        let next = aware(
            &compute_next_run(
                &json!({"kind": "cron", "expr": expr}),
                Some(base),
                None,
                h.store.clock(),
            )
            .unwrap(),
        );
        assert!(next > aware(base), "{base} -> {next}");
        if let Some(hm) = hm {
            assert_eq!(next.with_timezone(&tor).format("%H:%M").to_string(), hm);
        }
    }
}

// --- test_duration_dst.py ---

#[test]
fn duration_one_shot_and_interval_preserve_elapsed_time() {
    let cases = [
        ("America/Toronto", (2026, 3, 8, 1, 30)),
        ("America/Toronto", (2026, 11, 1, 0, 30)),
        ("Australia/Lord_Howe", (2026, 4, 5, 1, 45)),
        ("Australia/Lord_Howe", (2026, 10, 4, 1, 45)),
        ("UTC", (2026, 3, 8, 1, 30)),
    ];
    for (zone, (y, mo, d, hh, mm)) in cases {
        let tz: Tz = zone.parse().unwrap();
        let start = local(&tz, y, mo, d, hh, mm);
        let h = home_in(zone, start);
        let s = parse_schedule("in 2h", None, h.store.clock()).unwrap();
        let run_at = aware(s["run_at"].as_str().unwrap());
        assert_eq!(run_at.to_utc() - start, Duration::hours(2), "{zone}");
        assert_eq!(
            *run_at.offset(),
            chrono::Offset::fix(run_at.with_timezone(&tz).offset()),
            "{zone}"
        );
        for resume in [false, true] {
            let now = if resume {
                start + Duration::days(2)
            } else {
                start
            };
            h.clock.set(now);
            let sched = Value::Object(parse_schedule("every 2h", None, h.store.clock()).unwrap());
            let last = resume.then(|| isoformat(&start.with_timezone(&tz).fixed_offset()));
            let next =
                aware(&compute_next_run(&sched, last.as_deref(), None, h.store.clock()).unwrap());
            assert_eq!(
                next.to_utc() - start,
                Duration::hours(2),
                "{zone} resume={resume}"
            );
        }
    }
}

// --- test_due_scan_dst_fold.py ---

#[test]
fn due_scan_fold_one_interval_is_not_due_during_fold_zero() {
    let ny: Tz = "America/New_York".parse().unwrap();
    let now = Utc.with_ymd_and_hms(2026, 11, 1, 5, 1, 0).unwrap(); // 01:01 EDT
    let scheduled = Utc.with_ymd_and_hms(2026, 11, 1, 6, 0, 0).unwrap(); // 01:00 EST
    let h = home_in("America/New_York", now);
    let id = job_with(&h, "every 60m", |_| {});
    set_field(
        &h,
        &id,
        "next_run_at",
        json!(isoformat(&scheduled.with_timezone(&ny).fixed_offset())),
    );
    assert!(due_ids(&h).is_empty());
}

#[test]
fn due_scan_fold_hour_timers_measure_real_elapsed_time() {
    let ny: Tz = "America/New_York".parse().unwrap();
    let now = Utc.with_ymd_and_hms(2026, 11, 1, 6, 2, 0).unwrap(); // 01:02 EST
    let claimed = Utc.with_ymd_and_hms(2026, 11, 1, 5, 58, 0).unwrap(); // 01:58 EDT
    let h = home_in("America/New_York", now);
    let claim =
        json!({"at": isoformat(&claimed.with_timezone(&ny).fixed_offset()), "by": "peer-host:1"});
    assert!(hermes_cron::jobs::claim_is_live(
        Some(&claim),
        &h.store.clock().now(),
        300.0,
        &h.store
    ));
    let mut job: Map<String, Value> = serde_json::from_value(json!({
        "id": "dst-job", "schedule": {"kind": "interval", "minutes": 60}, "state": "scheduled",
        "next_run_at": isoformat(&Utc.with_ymd_and_hms(2026, 11, 1, 9, 0, 0).unwrap().with_timezone(&ny).fixed_offset()),
    })).unwrap();
    assert!(retry::plan_retry(
        &mut job,
        retry::MODEL_UNREACHABLE_CAUSE,
        &h.store
    ));
    let at = aware(job["next_run_at"].as_str().unwrap());
    assert_eq!(
        (at.to_utc() - now).num_seconds(),
        retry::RETRY_DELAYS_SECONDS[0]
    );
}

// --- test_catchup_policy.py ---

#[test]
fn catchup_policy_preserves_grace_and_manual() {
    for catch_up in [true, false] {
        let h = home_with(
            "UTC",
            at(24, 12, 0),
            CronSettings {
                catch_up_missed: catch_up,
                ..CronSettings::default()
            },
        );
        let now = h.store.clock().now();
        for (name, lag) in [("stale", 14400), ("grace", 30), ("manual", 14400)] {
            let id = h
                .store
                .create_job(CreateJob {
                    schedule: "every 1h".into(),
                    prompt: Some(name.into()),
                    ..CreateJob::default()
                })
                .unwrap()["id"]
                .as_str()
                .unwrap()
                .to_owned();
            let at = isoformat(&(now - Duration::seconds(lag)));
            set_field(&h, &id, "next_run_at", json!(at));
            if name == "manual" {
                set_field(&h, &id, "manual_run_at", json!(at));
            }
        }
        let mut due: Vec<String> = h
            .store
            .get_due_jobs()
            .unwrap()
            .iter()
            .map(|j| j["prompt"].as_str().unwrap().to_owned())
            .collect();
        due.sort();
        let want: Vec<&str> = if catch_up {
            vec!["grace", "manual", "stale"]
        } else {
            vec!["grace", "manual"]
        };
        assert_eq!(due, want);
        let stale = h
            .store
            .load_jobs()
            .unwrap()
            .into_iter()
            .find(|j| j["prompt"] == "stale")
            .unwrap();
        assert!(aware(stale["next_run_at"].as_str().unwrap()) > now);
    }
}

// --- test_last_failure_stamp.py ---

#[test]
fn last_failure_stamp_contract() {
    let h = utc_home(at(24, 8, 0));
    let id = job_with(&h, "every 1h", |_| {});
    let fail = |e: Option<&str>, st: Option<&str>| MarkRun {
        success: false,
        error: e.map(Into::into),
        status: st.map(Into::into),
        ..MarkRun::default()
    };
    assert!(
        h.store
            .mark_job_run(&id, &fail(Some("Script exited with code 1"), None))
            .unwrap()
    );
    let j = h.store.get_job(&id).unwrap().unwrap();
    assert_eq!(j["last_failure"]["detail"], "Script exited with code 1");
    assert_eq!(
        (j["last_status"].clone(), j["failure_streak"].clone()),
        (json!("error"), json!(1))
    );
    assert!(
        h.store
            .mark_job_run(
                &id,
                &MarkRun {
                    success: true,
                    ..MarkRun::default()
                }
            )
            .unwrap()
    );
    let j = h.store.get_job(&id).unwrap().unwrap();
    assert_eq!(
        (j["last_status"].clone(), j["failure_streak"].clone()),
        (json!("ok"), json!(0))
    );
    assert_eq!(j["last_failure"]["detail"], "Script exited with code 1");
    h.store
        .mark_job_run(&id, &fail(Some("second failure"), None))
        .unwrap();
    assert_eq!(
        h.store.get_job(&id).unwrap().unwrap()["last_failure"]["detail"],
        "second failure"
    );

    let id2 = job_with(&h, "every 1h", |_| {});
    h.store
        .mark_job_run(&id2, &fail(None, Some("blocked_config")))
        .unwrap();
    assert_eq!(
        h.store.get_job(&id2).unwrap().unwrap()["last_failure"]["detail"],
        "blocked_config"
    );

    let id3 = job_with(&h, "every 1h", |_| {});
    h.store
        .mark_job_run(
            &id3,
            &MarkRun {
                success: true,
                delivery_error: Some("webhook unreachable".into()),
                ..MarkRun::default()
            },
        )
        .unwrap();
    let j = h.store.get_job(&id3).unwrap().unwrap();
    assert!(j["last_failure"].is_null());
    assert_eq!(j["last_delivery_error"], "webhook unreachable");
    assert_eq!(j["last_status"], "delivery_failed");
}

// --- test_manual_run_extra_fire.py ---

fn fire(h: &Home, id: &str, opts: ClaimOpts) {
    let claimed = h
        .store
        .claim_job_for_fire(id, &opts)
        .unwrap()
        .expect("fire was not claimed");
    assert!(h.store.claim_dispatch(id).unwrap());
    let owner = claimed["fire_claim"]["by"].as_str().unwrap().to_owned();
    assert!(
        h.store
            .mark_job_run(
                id,
                &MarkRun {
                    success: true,
                    expected_fire_owner: Some(owner),
                    ..MarkRun::default()
                }
            )
            .unwrap()
    );
}

fn pdt(h: u32, m: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 28, h + 7, m, 0).unwrap()
}

#[test]
fn manual_run_keeps_the_scheduled_oneshot_and_it_still_fires() {
    let h = home_in("Etc/GMT+7", pdt(9, 0));
    let id = job_with(&h, "in 30m", |o| o.name = Some("reminder".into()));
    let slot = s(&find(&h.store, &id).unwrap(), "next_run_at")
        .unwrap()
        .to_owned();
    fire(
        &h,
        &id,
        ClaimOpts {
            manual: true,
            ..ClaimOpts::default()
        },
    );
    let after = h.store.get_job(&id).unwrap().unwrap();
    assert_eq!(
        (
            s(&after, "state"),
            &after["enabled"],
            s(&after, "next_run_at")
        ),
        (Some("scheduled"), &json!(true), Some(slot.as_str()))
    );
    assert_eq!(after["repeat"], json!({"times": 1, "completed": 0}));
    h.clock.advance(Duration::seconds(30 * 60 + 5));
    assert_eq!(due_ids(&h), vec![id.clone()]);
    fire(&h, &id, ClaimOpts::default());
    let done = h.store.get_job(&id).unwrap().unwrap();
    assert_eq!(
        (s(&done, "state"), &done["next_run_at"]),
        (Some("completed"), &Value::Null)
    );
    assert_eq!(done["repeat"], json!({"times": 1, "completed": 1}));
}

#[test]
fn gateway_forwarded_trigger_restores_the_slot_at_claim_time() {
    let h = home_in("Etc/GMT+7", pdt(9, 0));
    let id = job_with(&h, "in 30m", |_| {});
    let slot = s(&find(&h.store, &id).unwrap(), "next_run_at")
        .unwrap()
        .to_owned();
    h.store.trigger_job(&id, None).unwrap();
    assert_eq!(due_ids(&h), vec![id.clone()]);
    let claimed = h
        .store
        .claim_job_for_fire(&id, &ClaimOpts::default())
        .unwrap()
        .unwrap();
    assert_eq!(
        s(&find(&h.store, &id).unwrap(), "next_run_at"),
        Some(slot.as_str())
    );
    assert!(h.store.claim_dispatch(&id).unwrap());
    let owner = claimed["fire_claim"]["by"].as_str().unwrap().to_owned();
    h.store
        .mark_job_run(
            &id,
            &MarkRun {
                success: true,
                expected_fire_owner: Some(owner),
                ..MarkRun::default()
            },
        )
        .unwrap();
    let after = find(&h.store, &id).unwrap();
    assert_eq!(
        (s(&after, "state"), s(&after, "next_run_at")),
        (Some("scheduled"), Some(slot.as_str()))
    );
    assert_eq!(after["repeat"]["completed"], 0);
    assert!(!after.contains_key("manual_run_restore_at"));
}

#[test]
fn second_trigger_before_the_claim_keeps_the_original_slot() {
    let h = home_in("Etc/GMT+7", pdt(9, 0));
    let id = job_with(&h, "in 30m", |_| {});
    let slot = s(&find(&h.store, &id).unwrap(), "next_run_at")
        .unwrap()
        .to_owned();
    h.store.trigger_job(&id, None).unwrap();
    h.clock.advance(Duration::seconds(20));
    h.store.trigger_job(&id, None).unwrap();
    fire(&h, &id, ClaimOpts::default());
    let after = find(&h.store, &id).unwrap();
    assert_eq!(
        (s(&after, "state"), s(&after, "next_run_at")),
        (Some("scheduled"), Some(slot.as_str()))
    );
    assert_eq!(after["repeat"], json!({"times": 1, "completed": 0}));
}

#[test]
fn forwarded_recurring_run_survives_the_tick_advance() {
    let h = home_in("Etc/GMT+7", pdt(9, 0));
    let id = job_with(&h, "every 60m", |o| o.repeat = json!(1));
    let slot = s(&find(&h.store, &id).unwrap(), "next_run_at")
        .unwrap()
        .to_owned();
    h.clock.advance(Duration::minutes(20));
    h.store.trigger_job(&id, None).unwrap();
    let due = due_ids(&h);
    assert_eq!(due, vec![id.clone()]);
    h.store.advance_next_runs(&due).unwrap();
    fire(&h, &id, ClaimOpts::default());
    let after = find(&h.store, &id).unwrap();
    assert_eq!(
        (s(&after, "state"), s(&after, "next_run_at")),
        (Some("scheduled"), Some(slot.as_str()))
    );
    assert_eq!(after["repeat"], json!({"times": 1, "completed": 0}));
}

// --- test_atomic_paused_creation.py (store half) ---

#[test]
fn paused_creation_is_inert_until_operator_action() {
    let h = utc_home(at(24, 8, 0));
    let id = job_with(&h, "every 1h", |o| o.paused = true);
    let first = find(&h.store, &id).unwrap();
    assert_eq!(
        (&first["enabled"], s(&first, "state")),
        (&json!(false), Some("paused"))
    );
    assert!(
        first["paused_at"].is_string()
            && first["paused_reason"].is_string()
            && first["next_run_at"].is_null()
    );
    assert_eq!(
        s(&first, "paused_reason"),
        Some("Created paused; awaiting operator approval.")
    );
    assert!(!due_ids(&h).contains(&id));
    assert!(
        h.store
            .claim_job_for_fire(&id, &ClaimOpts::default())
            .unwrap()
            .is_none()
    );
    let resumed = h.store.resume_job(&id).unwrap().unwrap();
    assert!(
        resumed["enabled"] == json!(true)
            && resumed["next_run_at"].is_string()
            && resumed["paused_reason"].is_null()
    );
    let forced = job_with(&h, "every 1h", |o| {
        o.paused = true;
        o.paused_reason = Some("canary review".into());
    });
    assert!(
        h.store
            .claim_job_for_fire(
                &forced,
                &ClaimOpts {
                    force: true,
                    ..ClaimOpts::default()
                }
            )
            .unwrap()
            .is_some()
    );
}

#[test]
fn invalid_creation_is_rejected_without_writes() {
    let h = utc_home(at(24, 8, 0));
    let err = h.store.create_job(CreateJob {
        schedule: "every 1h".into(),
        prompt: Some("x".into()),
        paused_reason: Some("orphan".into()),
        ..CreateJob::default()
    });
    assert_eq!(
        err.unwrap_err().to_string(),
        "paused_reason requires paused=True."
    );
    assert!(h.store.load_jobs().unwrap().is_empty());
}

// --- test_claim_job_for_fire.py ---

#[test]
fn claim_job_for_fire_contract() {
    let h = utc_home(at(24, 8, 0));
    let id = job_with(&h, "every 5m", |_| {});
    let before = s(&find(&h.store, &id).unwrap(), "next_run_at")
        .unwrap()
        .to_owned();
    h.clock.advance(Duration::seconds(1));
    assert!(
        h.store
            .claim_job_for_fire(&id, &ClaimOpts::default())
            .unwrap()
            .is_some()
    );
    assert!(
        h.store
            .claim_job_for_fire(&id, &ClaimOpts::default())
            .unwrap()
            .is_none()
    );
    assert_ne!(
        s(&find(&h.store, &id).unwrap(), "next_run_at").unwrap(),
        before
    );
    // Stale (0 s TTL) claims are reclaimable, with a fresh owner token.
    let first_owner = find(&h.store, &id).unwrap()["fire_claim"]["by"].clone();
    let re = h
        .store
        .claim_job_for_fire(
            &id,
            &ClaimOpts {
                ttl_seconds: 0.0,
                ..ClaimOpts::default()
            },
        )
        .unwrap()
        .unwrap();
    assert_ne!(re["fire_claim"]["by"], first_owner);
    // The stale owner can neither heartbeat nor mark the replacement run.
    let stale = first_owner.as_str().unwrap();
    assert!(!h.store.heartbeat_fire_claim(&id, stale).unwrap());
    assert!(
        !h.store
            .mark_job_run(
                &id,
                &MarkRun {
                    success: true,
                    expected_fire_owner: Some(stale.into()),
                    ..MarkRun::default()
                }
            )
            .unwrap()
    );
    let owner = re["fire_claim"]["by"].as_str().unwrap();
    assert!(h.store.heartbeat_fire_claim(&id, owner).unwrap());
    assert!(
        h.store
            .mark_job_run(
                &id,
                &MarkRun {
                    success: true,
                    expected_fire_owner: Some(owner.into()),
                    ..MarkRun::default()
                }
            )
            .unwrap()
    );
    assert!(find(&h.store, &id).unwrap()["fire_claim"].is_null());

    let one = job_with(&h, "in 30m", |_| {});
    assert!(
        h.store
            .claim_job_for_fire(&one, &ClaimOpts::default())
            .unwrap()
            .is_some()
    );
    assert!(
        h.store
            .claim_job_for_fire(&one, &ClaimOpts::default())
            .unwrap()
            .is_none()
    );
    assert!(
        h.store
            .claim_job_for_fire("nope-does-not-exist", &ClaimOpts::default())
            .unwrap()
            .is_none()
    );

    let p = job_with(&h, "every 5m", |_| {});
    h.store.pause_job(&p, None, false).unwrap();
    assert!(
        h.store
            .claim_job_for_fire(&p, &ClaimOpts::default())
            .unwrap()
            .is_none()
    );
    assert!(
        h.store
            .claim_job_for_fire(
                &p,
                &ClaimOpts {
                    force: true,
                    ..ClaimOpts::default()
                }
            )
            .unwrap()
            .is_some()
    );
    let claimed = find(&h.store, &p).unwrap();
    assert_eq!(
        (&claimed["enabled"], s(&claimed, "state")),
        (&json!(true), Some("scheduled"))
    );
    assert!(
        claimed["paused_at"].is_null()
            && claimed["paused_reason"].is_null()
            && claimed["fire_claim"].is_object()
    );
}

// --- test_terminal_job_rearm.py ---

#[test]
fn terminal_job_rearm_contract() {
    let h = utc_home(at(24, 8, 0));
    let id = job_with(&h, "in 5m", |o| o.repeat = json!(3));
    h.clock.advance(Duration::minutes(5));
    set_field(&h, &id, "repeat", json!({"times": 3, "completed": 3}));
    h.store
        .mark_job_run(
            &id,
            &MarkRun {
                success: true,
                ..MarkRun::default()
            },
        )
        .unwrap();
    let finished = find(&h.store, &id).unwrap();
    assert_eq!(s(&finished, "state"), Some("completed"));
    let before = h.store.load_jobs().unwrap();
    let err = h.store.trigger_job(&id, None).unwrap_err().to_string();
    assert!(
        err.starts_with("Cannot run: job 'probe' is completed (terminal)."),
        "{err}"
    );
    assert_eq!(h.store.load_jobs().unwrap(), before);
    assert!(due_ids(&h).is_empty());
    assert_eq!(
        h.store
            .advance_next_runs(std::slice::from_ref(&id))
            .unwrap(),
        0
    );
    let mut u = Map::new();
    u.insert("enabled".into(), json!(true));
    assert!(
        h.store
            .update_job(&id, u)
            .unwrap_err()
            .to_string()
            .starts_with("Cannot activate terminal cron job")
    );
    let rearmed = h
        .store
        .rearm_oneshot(&id, "2026-10-24T10:00:00Z")
        .unwrap()
        .unwrap();
    assert_eq!(rearmed["schedule"]["kind"], "once");
    assert_eq!(rearmed["repeat"], json!({"times": 3, "completed": 0}));
    assert_eq!(
        (s(&rearmed, "state"), &rearmed["enabled"]),
        (Some("scheduled"), &json!(true))
    );
    assert_eq!(rearmed["next_run_at"], rearmed["schedule"]["run_at"]);
    assert_eq!(rearmed["last_run_at"], finished["last_run_at"]);
    let rec = job_with(&h, "every 1h", |_| {});
    assert_eq!(
        h.store
            .rearm_oneshot(&rec, "2026-10-24T10:00:00Z")
            .unwrap_err()
            .to_string(),
        "Cannot re-arm recurring jobs: re-arm is one-shot-only; use plain resume or cron run."
    );
    assert_eq!(
        h.store
            .pause_job(&id, None, false)
            .map(|_| ())
            .err()
            .map(|e| e.to_string()),
        None,
        "a re-armed one-shot is pausable again"
    );
}

#[test]
fn recurring_error_state_self_heals() {
    let h = utc_home(at(24, 8, 0));
    let id = job_with(&h, "every 1h", |_| {});
    set_field(&h, &id, "state", json!("error"));
    set_field(&h, &id, "next_run_at", Value::Null);
    let stuck = find(&h.store, &id).unwrap();
    assert_eq!(
        (s(&stuck, "state"), &stuck["enabled"]),
        (Some("error"), &json!(true))
    );
    h.store.get_due_jobs().unwrap();
    let healed = find(&h.store, &id).unwrap();
    assert!(healed["next_run_at"].is_string());
    assert_eq!(s(&healed, "state"), Some("scheduled"));
    set_field(&h, &id, "state", json!("error"));
    let paused = h.store.pause_job(&id, None, false).unwrap().unwrap();
    assert_eq!(
        (s(&paused, "state"), &paused["enabled"]),
        (Some("paused"), &json!(false))
    );
    let resumed = h.store.resume_job(&id).unwrap().unwrap();
    assert_eq!(s(&resumed, "state"), Some("scheduled"));
}

// --- test_per_job_timezone.py ---

#[test]
fn per_job_timezone_east_of_profile_fires_on_time() {
    for zone in ["America/New_York", "Asia/Hong_Kong"] {
        let tz: Tz = zone.parse().unwrap();
        let nine = local(&tz, 2026, 10, 22, 9, 0);
        let h = home_in("America/Los_Angeles", nine);
        let id = job_with(&h, "0 9 * * 1-5", |o| o.timezone = json!(zone));
        let stored_instant = isoformat(&nine.with_timezone(&tz).fixed_offset());
        set_field(&h, &id, "next_run_at", json!(stored_instant));
        assert_eq!(due_ids(&h), vec![id.clone()], "{zone}");
        assert_eq!(
            s(&find(&h.store, &id).unwrap(), "next_run_at"),
            Some(stored_instant.as_str())
        );
    }
}

#[test]
fn per_job_timezone_next_run_lands_on_job_wall_clock_and_pin_validation() {
    let ny: Tz = "America/New_York".parse().unwrap();
    let h = home_in("America/Los_Angeles", local(&ny, 2026, 10, 22, 10, 0));
    let sched = json!({"kind": "cron", "expr": "0 9 * * 1-5"});
    let base = isoformat(
        &ny.with_ymd_and_hms(2026, 10, 22, 10, 0, 0)
            .unwrap()
            .fixed_offset(),
    );
    let pinned = aware(&compute_next_run(&sched, Some(&base), Some(ny), h.store.clock()).unwrap());
    assert_eq!(
        pinned
            .with_timezone(&ny)
            .format("%Y-%m-%d %H:%M")
            .to_string(),
        "2026-10-23 09:00"
    );
    // grace_minutes only on cron schedules; zones validated; cleared pin drops the key.
    let err = h.store.create_job(CreateJob {
        schedule: "every 1h".into(),
        prompt: Some("p".into()),
        grace_minutes: json!(5),
        ..CreateJob::default()
    });
    assert_eq!(
        err.unwrap_err().to_string(),
        "grace_minutes only applies to cron schedules (a fixed wall clock that can be missed); this job's schedule kind is 'interval'."
    );
    let id = job_with(&h, "0 9 * * 1-5", |o| {
        o.timezone = json!("America/New_York");
        o.grace_minutes = json!(0);
    });
    let rec = find(&h.store, &id).unwrap();
    assert_eq!(
        (s(&rec, "timezone"), &rec["grace_minutes"]),
        (Some("America/New_York"), &json!(0))
    );
    let mut u = Map::new();
    u.insert("timezone".into(), json!(""));
    h.store.update_job(&id, u).unwrap();
    assert!(!find(&h.store, &id).unwrap().contains_key("timezone"));
    // Offset-less one-shot is the pinned zone's wall clock.
    let one = job_with(&h, "2026-10-23T09:00:00", |o| {
        o.timezone = json!("America/New_York")
    });
    assert_eq!(
        s(&find(&h.store, &one).unwrap(), "next_run_at"),
        Some("2026-10-23T09:00:00-04:00")
    );
}

// --- test_scheduled_occurrence.py / test_execution_ledger.py ---

#[test]
fn completed_occurrence_blocks_a_second_fire() {
    let h = utc_home(at(24, 8, 0));
    let id = job_with(&h, "every 1h", |_| {});
    let slot = s(&find(&h.store, &id).unwrap(), "next_run_at")
        .unwrap()
        .to_owned();
    h.clock.advance(Duration::hours(1));
    let e = hermes_cron::ledger::create_execution(&h.store, &id, "builtin", Some(&slot)).unwrap();
    let eid = e["id"].as_str().unwrap();
    hermes_cron::ledger::mark_execution_running(&h.store, eid)
        .unwrap()
        .unwrap();
    hermes_cron::ledger::finish_execution(&h.store, eid, true, None, Some("delivered"), false)
        .unwrap()
        .unwrap();
    // Terminal rows are immutable.
    assert!(
        hermes_cron::ledger::finish_execution(&h.store, eid, false, Some("x"), None, false)
            .unwrap()
            .is_none()
    );
    assert!(
        due_ids(&h).is_empty(),
        "a completed occurrence never fires twice"
    );
    let rec = find(&h.store, &id).unwrap();
    assert_eq!(s(&rec, "next_run_at"), Some("2026-10-24T10:00:00+00:00"));
}

// --- test_notepad.py ---

#[test]
fn notepad_contract() {
    use hermes_cron::notepad::*;
    let h = utc_home(at(24, 8, 0));
    let st = &h.store;
    assert_eq!(clear_notepad(st, "job").unwrap(), 0);
    assert!(!st.cron_dir().join("notepad.db").exists());
    set_note(st, "job", "cursor", "42").unwrap();
    assert_eq!(
        get_note(st, "job", "cursor").unwrap().as_deref(),
        Some("42")
    );
    assert_eq!(get_note(st, "job", "missing").unwrap(), None);
    set_note(st, "job", "cursor", "43").unwrap();
    assert_eq!(
        get_note(st, "job", "cursor").unwrap().as_deref(),
        Some("43")
    );
    set_note(st, "job", "a", "1").unwrap();
    set_note(st, "other", "a", "x").unwrap();
    let keys: Vec<String> = list_notes(st, "job")
        .unwrap()
        .iter()
        .map(|n| n["key"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(keys, ["a", "cursor"]);
    assert!(delete_note(st, "job", "a").unwrap());
    assert!(!delete_note(st, "job", "a").unwrap());
    assert_eq!(
        set_note(st, "job", "big", &"x".repeat(MAX_VALUE_BYTES + 1))
            .unwrap_err()
            .to_string(),
        "value too large (max 16384 bytes per key)"
    );
    assert!(set_note(st, "job", "big", &"x".repeat(MAX_VALUE_BYTES)).is_ok());
    assert_eq!(
        set_note(st, "job", &"k".repeat(129), "v")
            .unwrap_err()
            .to_string(),
        "key too long (max 128 characters)"
    );
    assert_eq!(
        set_note(st, "job", "", "v").unwrap_err().to_string(),
        "key must be non-empty"
    );
    for i in 0..2 {
        set_note(st, "job", &format!("f{i}"), &"y".repeat(MAX_VALUE_BYTES)).unwrap();
    }
    assert!(
        set_note(st, "job", "f2", &"y".repeat(MAX_VALUE_BYTES))
            .unwrap_err()
            .to_string()
            .starts_with("notepad full: job 'job'")
    );
    assert!(
        set_note(st, "other", "f4", &"y".repeat(MAX_VALUE_BYTES)).is_ok(),
        "the cap counts only this job"
    );
    assert_eq!(render_notepad_section(st, "empty"), "");
    assert!(
        render_notepad_section(st, "other")
            .starts_with("## Job notepad (persistent across runs)\n")
    );
    assert_eq!(clear_notepad(st, "job").unwrap(), 4);
    assert_eq!(list_notes(st, "other").unwrap().len(), 2);
}

#[test]
fn remove_job_clears_notepad_and_output() {
    let h = utc_home(at(24, 8, 0));
    let id = job_with(&h, "every 1h", |_| {});
    hermes_cron::notepad::set_note(&h.store, &id, "k", "v").unwrap();
    h.store.save_job_output(&id, "doc").unwrap();
    assert!(h.store.remove_job(&id, false).unwrap());
    assert!(
        hermes_cron::notepad::list_notes(&h.store, &id)
            .unwrap()
            .is_empty()
    );
    assert!(!h.store.job_output_dir(&id).unwrap().exists());
}

// --- test_cron_empty_payload.py / test_cron_explicit_empty_toolsets.py / test_job_args.py ---

#[test]
fn payload_and_toolset_validation() {
    let h = utc_home(at(24, 8, 0));
    let skill_only = h
        .store
        .create_job(CreateJob {
            schedule: "every 1h".into(),
            skills: Some(json!(["research", "research", " "])),
            ..CreateJob::default()
        })
        .unwrap();
    assert_eq!(
        (
            skill_only["skills"].clone(),
            skill_only["skill"].clone(),
            skill_only["name"].clone()
        ),
        (json!(["research"]), json!("research"), json!("research"))
    );
    let id = skill_only["id"].as_str().unwrap();
    let mut u = Map::new();
    u.insert("skills".into(), json!([]));
    assert_eq!(
        h.store.update_job(id, u).unwrap_err().to_string(),
        hermes_cron::jobs::EMPTY_PAYLOAD_ERROR
    );
    let none = h
        .store
        .create_job(CreateJob {
            schedule: "every 1h".into(),
            prompt: Some("p".into()),
            enabled_toolsets: json!([]),
            ..CreateJob::default()
        })
        .unwrap();
    assert_eq!(
        none["enabled_toolsets"],
        json!([]),
        "an explicit empty allowlist persists as []"
    );
    let bad = h.store.create_job(CreateJob {
        schedule: "every 1h".into(),
        prompt: Some("p".into()),
        enabled_toolsets: json!("web"),
        ..CreateJob::default()
    });
    assert_eq!(
        bad.unwrap_err().to_string(),
        "enabled_toolsets must be a list of toolset names (or [] for none)."
    );
    let no_agent = h.store.create_job(CreateJob {
        schedule: "every 1h".into(),
        prompt: Some("p".into()),
        no_agent: true,
        ..CreateJob::default()
    });
    assert_eq!(
        no_agent.unwrap_err().to_string(),
        hermes_cron::lifecycle::NO_AGENT_WITHOUT_SCRIPT_ERROR
    );
    let cmd = h.store.create_job(CreateJob {
        schedule: "every 1h".into(),
        script: json!("echo hi"),
        no_agent: true,
        ..CreateJob::default()
    });
    assert!(
        cmd.unwrap_err()
            .to_string()
            .starts_with("script must name a file under")
    );
    let restart = h.store.create_job(CreateJob {
        schedule: "every 1h".into(),
        prompt: Some("run `hermes gateway restart`".into()),
        ..CreateJob::default()
    });
    assert!(
        restart
            .unwrap_err()
            .to_string()
            .starts_with("Blocked: cron job contains a gateway lifecycle command")
    );
    let eff = h.store.create_job(CreateJob {
        schedule: "every 1h".into(),
        prompt: Some("p".into()),
        reasoning_effort: json!("hgih"),
        ..CreateJob::default()
    });
    assert!(
        eff.unwrap_err()
            .to_string()
            .starts_with("Invalid reasoning_effort 'hgih'.")
    );
    let r = h
        .store
        .create_job(CreateJob {
            schedule: "every 1h".into(),
            prompt: Some("p".into()),
            reasoning_effort: json!("False"),
            repeat: json!("3"),
            ..CreateJob::default()
        })
        .unwrap();
    assert_eq!(
        (r["reasoning_effort"].clone(), r["repeat"]["times"].clone()),
        (json!("none"), json!(3))
    );
    assert_eq!(hermes_cron::jobs::repeat_display(&r), "3 times");
}

#[test]
fn ambiguous_name_reference_is_refused() {
    let h = utc_home(at(24, 8, 0));
    job_with(&h, "every 1h", |o| o.name = Some("Daily".into()));
    job_with(&h, "every 1h", |o| o.name = Some("daily".into()));
    let err = h.store.resolve_job_ref("DAILY").unwrap_err().to_string();
    assert!(
        err.starts_with("Job name 'DAILY' is ambiguous — matches 2 jobs: "),
        "{err}"
    );
}

#[test]
fn schedule_kind_change_rederives_repeat() {
    let h = utc_home(at(24, 8, 0));
    let id = job_with(&h, "in 30m", |_| {});
    let mut u = Map::new();
    u.insert("schedule".into(), json!("every 2h"));
    let j = h.store.update_job(&id, u).unwrap().unwrap();
    assert_eq!(j["repeat"]["times"], Value::Null);
    assert_eq!(j["next_run_at"], "2026-10-24T10:00:00+00:00");
    let mut u = Map::new();
    u.insert("schedule".into(), json!("in 1h"));
    let j = h.store.update_job(&id, u).unwrap().unwrap();
    assert_eq!(j["repeat"]["times"], 1);
}
