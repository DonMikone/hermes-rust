//! Translation of the Go port's `internal/cron/schedule_test.go` and `store_test.go`.
//! Expectations follow upstream @ pin where the Go port drifted (`// upstream drift:`).

mod common;

use common::*;
use hermes_cron::CreateJob;
use hermes_cron::schedule::{compute_grace_seconds, compute_next_run, parse_schedule};
use serde_json::{Map, Value, json};

fn parse(c: &hermes_cron::clock::Clock, s: &str) -> hermes_cron::Result<Map<String, Value>> {
    parse_schedule(s, None, c)
}

#[test]
fn test_parse_schedule() {
    let h = utc_home(at(24, 8, 0));
    let c = h.store.clock();
    let ok: &[(&str, Value)] = &[
        (
            "30m",
            json!({"kind": "interval", "minutes": 30, "display": "every 30m"}),
        ),
        (
            "every 2h",
            json!({"kind": "interval", "minutes": 120, "display": "every 120m"}),
        ),
        (
            "1d",
            json!({"kind": "interval", "minutes": 1440, "display": "every 1440m"}),
        ),
        (
            "hour",
            json!({"kind": "interval", "minutes": 60, "display": "every 60m"}),
        ),
        (
            "  30m ",
            json!({"kind": "interval", "minutes": 30, "display": "every 30m"}),
        ),
        (
            "0 9 * * *",
            json!({"kind": "cron", "expr": "0 9 * * *", "display": "0 9 * * *"}),
        ),
        (
            "*/15 9-17 * * 1-5",
            json!({"kind": "cron", "expr": "*/15 9-17 * * 1-5", "display": "*/15 9-17 * * 1-5"}),
        ),
        (
            "2026-11-01T09:00:00Z",
            json!({"kind": "once", "run_at": "2026-11-01T09:00:00+00:00", "display": "once at 2026-11-01 09:00"}),
        ),
        (
            "2026-11-01T09:00:00+02:00",
            json!({"kind": "once", "run_at": "2026-11-01T09:00:00+02:00", "display": "once at 2026-11-01 09:00"}),
        ),
        (
            "2026-11-01",
            json!({"kind": "once", "run_at": "2026-11-01T00:00:00+00:00", "display": "once at 2026-11-01 00:00"}),
        ),
        (
            "in 30m",
            json!({"kind": "once", "run_at": "2026-10-24T08:30:00+00:00", "display": "once in 30m"}),
        ),
        // upstream drift: cron/jobs.py:_natural_every_to_cron turns weekday phrases into cron.
        (
            "every monday 9am",
            json!({"kind": "cron", "expr": "0 9 * * 1", "display": "every monday 9am"}),
        ),
        // upstream drift: croniter accepts a 6th (seconds) field and named weekdays (jobs.py:814).
        (
            "0 9 * * * *",
            json!({"kind": "cron", "expr": "0 9 * * * *", "display": "0 9 * * * *"}),
        ),
        (
            "0 9 * * MON",
            json!({"kind": "cron", "expr": "0 9 * * MON", "display": "0 9 * * MON"}),
        ),
    ];
    for (input, want) in ok {
        assert_eq!(&Value::Object(parse(c, input).unwrap()), want, "{input}");
    }
    let bad = [
        ("banana", "Invalid schedule 'banana'"),
        ("0 25 * * *", "Invalid cron expression '0 25 * * *'"),
        ("*/0 * * * *", "Invalid cron expression"),
        (
            "2026-11-01T99:00:00Z",
            "Invalid timestamp '2026-11-01T99:00:00Z'",
        ),
    ];
    for (input, want) in bad {
        let err = parse(c, input).unwrap_err().to_string();
        assert!(err.starts_with(want), "{input}: {err}");
    }
}

#[test]
fn test_parse_schedule_naive_timestamp_uses_now_zone() {
    let h = home_in("Etc/GMT-1", at(24, 8, 0));
    let got = parse(h.store.clock(), "2026-11-01T09:00").unwrap();
    assert_eq!(got["run_at"], "2026-11-01T09:00:00+01:00");
}

#[test]
fn test_next_run() {
    let h = utc_home(at(24, 8, 0));
    let c = h.store.clock();
    let cases: &[(&str, Option<&str>, Option<&str>)] = &[
        ("30m", None, Some("2026-10-24T08:30:00+00:00")),
        (
            "30m",
            Some("2026-10-24T07:10:00+00:00"),
            Some("2026-10-24T07:40:00+00:00"),
        ),
        ("0 9 * * *", None, Some("2026-10-24T09:00:00+00:00")),
        (
            "0 9 * * *",
            Some("2026-10-24T09:00:00+00:00"),
            Some("2026-10-25T09:00:00+00:00"),
        ),
        ("0 9 * * 1", None, Some("2026-10-26T09:00:00+00:00")),
        (
            "2026-10-24T09:30:00Z",
            None,
            Some("2026-10-24T09:30:00+00:00"),
        ),
        (
            "2026-10-24T09:30:00Z",
            Some("2026-10-24T09:30:00+00:00"),
            None,
        ),
        (
            "2026-10-24T07:59:00Z",
            None,
            Some("2026-10-24T07:59:00+00:00"),
        ),
        ("2026-10-24T07:00:00Z", None, None),
    ];
    for (sched, last, want) in cases {
        let s = Value::Object(parse(c, sched).unwrap());
        assert_eq!(
            compute_next_run(&s, *last, None, c).as_deref(),
            *want,
            "{sched} {last:?}"
        );
    }
}

#[test]
fn test_grace() {
    let h = utc_home(at(24, 8, 0));
    let c = h.store.clock();
    for (sched, want) in [("1m", 120), ("30m", 900), ("0 9 * * *", 7200), ("1d", 7200)] {
        let s = Value::Object(parse(c, sched).unwrap());
        assert_eq!(compute_grace_seconds(&s, None, c), want, "{sched}");
    }
}

#[test]
fn test_cron_expression_bounds() {
    let h = utc_home(at(24, 8, 7));
    let c = h.store.clock();
    for (expr, want) in [
        ("*/15 * * * *", Some("2026-10-24T08:15:00+00:00")),
        ("5/15 * * * *", Some("2026-10-24T08:20:00+00:00")),
        ("0 0 1 * *", Some("2026-11-01T00:00:00+00:00")),
        ("30 2 * * *", Some("2026-10-25T02:30:00+00:00")),
        ("0 9 1-7 * 6", Some("2026-10-24T09:00:00+00:00")),
        ("0 9 * * 0,6", Some("2026-10-24T09:00:00+00:00")),
        ("0 9 31 2 *", None),
    ] {
        let s = Value::Object(parse(c, expr).unwrap());
        assert_eq!(
            compute_next_run(&s, None, None, c).as_deref(),
            want,
            "{expr}"
        );
    }
}

const JOBS_FIXTURE: &str = r#"{
  "jobs": [
    {
      "id": "abc123def456",
      "name": "nightly",
      "prompt": "Summarize the repo",
      "skills": ["research"],
      "skill": "research",
      "model": "claude-opus-5-5",
      "provider": "anthropic",
      "base_url": null,
      "script": null,
      "no_agent": false,
      "monitor_script": null,
      "monitor_url": null,
      "monitor_state": {"fingerprint": "deadbeef"},
      "context_from": ["other-job"],
      "schedule": {"kind": "interval", "minutes": 30, "display": "every 30m", "timezone": "UTC"},
      "schedule_display": "every 30m",
      "repeat": {"times": null, "completed": 3, "limit_reached": false},
      "enabled": true,
      "state": "scheduled",
      "paused_at": null,
      "paused_reason": null,
      "created_at": "2026-10-20T08:00:00+00:00",
      "next_run_at": "2026-10-24T08:30:00+00:00",
      "last_run_at": "2026-10-24T08:00:00+00:00",
      "last_status": "ok",
      "last_error": null,
      "last_delivery_error": null,
      "last_delivery_unverified": null,
      "last_failure": null,
      "failure_streak": 0,
      "deliver": ["local"],
      "origin": {"platform": "cli", "chat_id": "c1"},
      "enabled_toolsets": ["web"],
      "workdir": "/tmp/work",
      "attach_to_session": true,
      "reasoning_effort": "high",
      "pending_slot": "2026-10-24T08:30:00+00:00",
      "last_fire_error": {"at": "2026-10-23T08:30:00+00:00", "detail": "gateway down"},
      "failure_deliver": "telegram"
    }
  ],
  "updated_at": "2026-10-24T08:00:00+00:00",
  "schema_version": 3
}"#;

#[test]
fn test_store_round_trip_preserves_unknown_keys() {
    let h = utc_home(at(24, 8, 0));
    std::fs::create_dir_all(h.store.cron_dir()).unwrap();
    std::fs::write(h.store.jobs_file(), JOBS_FIXTURE).unwrap();
    let jobs = h.store.load_jobs().unwrap();
    assert_eq!(jobs.len(), 1);
    h.store.save_jobs(jobs, &[], false).unwrap();
    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(h.store.jobs_file()).unwrap()).unwrap();
    let fixture: Value = serde_json::from_str(JOBS_FIXTURE).unwrap();
    // Every key, nested leftovers and key order included, survives untouched.
    assert_eq!(saved["jobs"][0], fixture["jobs"][0]);
    let saved_keys: Vec<&String> = saved["jobs"][0].as_object().unwrap().keys().collect();
    let want_keys: Vec<&String> = fixture["jobs"][0].as_object().unwrap().keys().collect();
    assert_eq!(saved_keys, want_keys);
    // upstream drift: _stage_jobs_payload writes {"jobs", "updated_at": now}; envelope extras
    // (schema_version) are not kept and updated_at is refreshed.
    assert_eq!(
        saved.as_object().unwrap().keys().collect::<Vec<_>>(),
        ["jobs", "updated_at"]
    );
    assert_eq!(saved["updated_at"], "2026-10-24T08:00:00+00:00");
    // Upstream's json.dump(indent=2) layout.
    let text = std::fs::read_to_string(h.store.jobs_file()).unwrap();
    assert!(text.starts_with("{\n  \"jobs\": [\n    {\n      \"id\": \"abc123def456\","));
}

#[test]
fn test_store_load_missing_file() {
    let h = utc_home(at(24, 8, 0));
    assert!(h.store.load_jobs().unwrap().is_empty());
}

fn create(h: &Home, schedule: &str, prompt: &str) -> hermes_cron::Result<hermes_cron::Job> {
    h.store.create_job(CreateJob {
        schedule: schedule.into(),
        prompt: Some(prompt.into()),
        ..CreateJob::default()
    })
}

#[test]
fn test_store_add_update_remove() {
    let h = utc_home(at(24, 8, 0));
    let job = create(&h, "30m", "say hi").unwrap();
    let id = job["id"].as_str().unwrap().to_owned();
    let got = h.store.get_job(&id).unwrap().unwrap();
    assert_eq!(got["prompt"], "say hi");
    assert_eq!(got["next_run_at"], "2026-10-24T08:30:00+00:00");
    let mut u = Map::new();
    u.insert("last_status".into(), json!("ok"));
    h.store.update_job(&id, u).unwrap();
    assert_eq!(h.store.get_job(&id).unwrap().unwrap()["last_status"], "ok");
    assert!(h.store.remove_job(&id, false).unwrap());
    assert!(!h.store.remove_job(&id, false).unwrap());
    assert!(h.store.load_jobs().unwrap().is_empty());
}

#[test]
fn test_store_save_is_atomic() {
    let h = utc_home(at(24, 8, 0));
    create(&h, "30m", "say hi").unwrap();
    for e in std::fs::read_dir(h.store.cron_dir()).unwrap() {
        let name = e.unwrap().file_name().to_string_lossy().into_owned();
        // upstream drift: ensure_dirs() also creates cron/output/.
        assert!(
            ["jobs.json", ".jobs.lock", "output"].contains(&name.as_str()),
            "stray file {name}"
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(h.store.jobs_file())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[test]
fn test_new_job() {
    let h = utc_home(at(24, 8, 0));
    let job = h
        .store
        .create_job(CreateJob {
            name: Some("nightly".into()),
            schedule: "0 9 * * *".into(),
            prompt: Some("report".into()),
            repeat: json!(2),
            ..CreateJob::default()
        })
        .unwrap();
    assert_eq!(job["id"].as_str().unwrap().len(), 12);
    assert_eq!(
        (
            job["name"].clone(),
            job["state"].clone(),
            job["enabled"].clone()
        ),
        (json!("nightly"), json!("scheduled"), json!(true))
    );
    assert_eq!(job["schedule_display"], "0 9 * * *");
    assert_eq!(job["next_run_at"], "2026-10-24T09:00:00+00:00");
    assert_eq!(job["created_at"], "2026-10-24T08:00:00+00:00");
    assert_eq!(job["repeat"], json!({"times": 2, "completed": 0}));
    assert!(create(&h, "2026-10-24T07:59:00Z", "p").is_ok());
    assert_eq!(
        create(&h, "2026-10-24T07:00:00Z", "p")
            .unwrap_err()
            .to_string(),
        "Requested one-shot time 2026-10-24T07:00:00+00:00 is more than 120s in the past and cannot be scheduled."
    );
    assert_eq!(
        create(&h, "30m", "").unwrap_err().to_string(),
        hermes_cron::jobs::EMPTY_PAYLOAD_ERROR
    );
    assert!(create(&h, "banana", "p").is_err());
}
