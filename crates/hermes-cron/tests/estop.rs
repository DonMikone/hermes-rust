//! Pause (ESTOP) holds cron dispatch (upstream `tests/cron/test_estop.py`).

mod common;

use chrono::Duration;
use common::*;
use hermes_cron::CreateJob;

#[tokio::test(flavor = "multi_thread")]
async fn engaged_pause_dispatches_nothing_until_resume() {
    let h = utc_home(at(24, 8, 0));
    let id = h
        .store
        .create_job(CreateJob {
            schedule: "30m".into(),
            prompt: Some("report".into()),
            ..CreateJob::default()
        })
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let hooks = FakeHooks::ok(h.store.clone());
    let sched = scheduler(&hooks);
    hermes_core::estop::engage(h.dir.path(), Some("maint")).unwrap();
    h.clock.advance(Duration::minutes(31));
    assert_eq!(sched.tick(true).await.unwrap(), 0);
    assert_eq!(sched.tick(true).await.unwrap(), 0);
    assert!(hooks.runs().is_empty());
    // The due slot is not consumed while paused.
    let before = find(&h.store, &id).unwrap();
    assert_eq!(s(&before, "next_run_at"), Some("2026-10-24T08:30:00+00:00"));

    // A corrupt sentinel still holds dispatch (fail safe).
    std::fs::write(h.dir.path().join("ESTOP"), "garbage").unwrap();
    assert_eq!(sched.tick(true).await.unwrap(), 0);

    assert!(hermes_core::estop::disengage(h.dir.path()).unwrap());
    assert_eq!(sched.tick(true).await.unwrap(), 1);
    assert_eq!(hooks.runs().len(), 1);
}
