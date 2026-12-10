//! Failure-path and manual-run planners that move a job's `next_run_at`:
//! [`extra_fire`] (`cron/extra_fire.py`), [`quota_hold`] (`cron/quota_hold.py`) and
//! [`retry`] (`cron/unreachable_retry.py`).

/// Manual runs are EXTRA fires: the pending occurrence and the `repeat` budget stay untouched.
pub mod extra_fire {
    use serde_json::{Map, Value};

    use crate::clock::{Dt, parse_aware};
    use crate::store::{CronStore, Job};

    /// `trigger_job`'s overwritten `next_run_at`.
    pub const RESTORE_KEY: &str = "manual_run_restore_at";
    const CLAIM_KEY: &str = "extra_slot";
    const MARKERS: [&str; 3] = ["manual_run_at", RESTORE_KEY, "manual_run_prompt"];

    /// A `trigger_job` run-now not claimed yet.
    pub fn queued(job: &Job) -> bool {
        matches!(job.get("manual_run_at"), Some(m) if !m.is_null() && Some(m) == job.get("next_run_at"))
            && job.contains_key(RESTORE_KEY)
    }

    /// The slot a new `trigger_job` must save.
    pub fn restore_target(job: &Job) -> Value {
        if queued(job) {
            job.get(RESTORE_KEY).cloned().unwrap_or(Value::Null)
        } else {
            job.get("next_run_at").cloned().unwrap_or(Value::Null)
        }
    }

    fn future_slot(value: Option<&Value>, now: &Dt, store: &CronStore) -> Option<String> {
        let s = value?.as_str()?;
        let parsed = parse_aware(s, store.clock().profile_zone())?;
        (parsed > *now).then(|| s.to_owned())
    }

    /// The still-future scheduled instant an explicit run-now must leave in place.
    pub fn pending_slot(
        job: &Job,
        now: &Dt,
        manual_fire: bool,
        store: &CronStore,
    ) -> Option<String> {
        let stored = job.get("next_run_at");
        if job.get("manual_run_at") == stored {
            return future_slot(job.get(RESTORE_KEY), now, store);
        }
        if manual_fire {
            future_slot(stored, now, store)
        } else {
            None
        }
    }

    /// Mark the fresh `fire_claim` as an extra fire and put `next_run_at` back on `slot`.
    pub fn stamp_claim(job: &mut Job, slot: &str) {
        if let Some(Value::Object(claim)) = job.get_mut("fire_claim") {
            claim.insert(CLAIM_KEY.into(), Value::String(slot.into()));
        }
        job.insert("next_run_at".into(), Value::String(slot.into()));
        job.remove(RESTORE_KEY);
    }

    pub fn is_extra(job: &Job) -> bool {
        job.get("fire_claim")
            .and_then(Value::as_object)
            .is_some_and(|c| crate::jobs::truthy(c.get(CLAIM_KEY)))
    }

    /// Run-now markers of a trigger that landed while this extra fire was in flight.
    pub fn held_markers(job: &Job) -> Map<String, Value> {
        if !queued(job) {
            return Map::new();
        }
        MARKERS
            .iter()
            .filter_map(|k| job.get(*k).map(|v| ((*k).to_owned(), v.clone())))
            .collect()
    }

    /// Move `next_run_at` from a failure-path planner; a queued run-now moves with it.
    pub fn reschedule(job: &mut Job, at: &str) {
        if queued(job) {
            job.insert("manual_run_at".into(), Value::String(at.into()));
        }
        job.insert("next_run_at".into(), Value::String(at.into()));
    }

    /// After an extra fire: keep the pending slot; a passed slot fires at once (one-shot) or
    /// moves to its next natural occurrence (recurring).
    pub fn settle(job: &mut Job, now: &str, store: &CronStore) {
        let Some(now_dt) = parse_aware(now, store.clock().profile_zone()) else {
            return;
        };
        if queued(job) || future_slot(job.get("next_run_at"), &now_dt, store).is_some() {
            return;
        }
        if crate::jobs::schedule_kind(job) == Some("once") {
            job.insert("next_run_at".into(), Value::String(now.into()));
        } else if let Some(next) = crate::schedule::compute_next_run(
            job.get("schedule").unwrap_or(&Value::Null),
            Some(now),
            crate::schedule::zone_for_job(job),
            store.clock(),
        ) {
            job.insert("next_run_at".into(), Value::String(next));
        }
    }
}

/// Hold fires while a provider's usage window is known to be closed (#89376).
pub mod quota_hold {
    use serde_json::Value;
    use std::sync::LazyLock;

    use crate::clock::{Dt, Zone, isoformat, parse_aware, seconds_after};
    use crate::schedule::{compute_next_run, schedule_cadence_seconds, zone_for_job};
    use crate::store::{CronStore, Job};

    pub const STATE_KEY: &str = "quota_hold_until";
    pub const SCHEDULE_EXPR_KEY: &str = "quota_hold_cron_expr";
    pub const HOLD_SLACK_SECONDS: f64 = 60.0;

    /// The wait hint of a rate-limited provider error text (`retry after <N>s`).
    pub fn retry_after_seconds(text: &str) -> Option<f64> {
        static RE: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r"(?i)retry after (\d+)s").unwrap());
        let n: f64 = RE.captures(text)?[1].parse().ok()?;
        (n > 0.0).then_some(n)
    }

    /// True while the job is parked inside a provider window.
    pub fn hold_active(job: &Job, now: &Dt, store: &CronStore) -> bool {
        job.get(STATE_KEY)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .and_then(|s| parse_aware(s, store.clock().profile_zone()))
            .is_some_and(|until| until > *now)
    }

    pub fn clear_state(job: &mut Job) {
        job.remove(STATE_KEY);
        job.remove(SCHEDULE_EXPR_KEY);
    }

    /// The exact off-lattice cron fire parked by [`plan_hold`].
    pub fn is_recovery_fire(job: &Job, next_run: &str) -> bool {
        let schedule = job.get("schedule");
        crate::jobs::schedule_kind(job) == Some("cron")
            && job.get(STATE_KEY).and_then(Value::as_str) == Some(next_run)
            && job.get(SCHEDULE_EXPR_KEY).unwrap_or(&Value::Null)
                == schedule.and_then(|s| s.get("expr")).unwrap_or(&Value::Null)
    }

    fn window_end(hold_seconds: f64, store: &CronStore) -> Dt {
        seconds_after(
            &store.clock().now(),
            hold_seconds + HOLD_SLACK_SECONDS,
            store.clock().profile_zone(),
        )
    }

    /// `plan_hold`: park a failed recurring run past the closed window. True when parked.
    pub fn plan_hold(
        job: &mut Job,
        hold_seconds: f64,
        recover_consumed_fire: bool,
        store: &CronStore,
    ) -> bool {
        let schedule = job.get("schedule").cloned().unwrap_or(Value::Null);
        let kind = schedule.get("kind").and_then(Value::as_str);
        if !matches!(kind, Some("cron" | "interval")) || crate::jobs::state_is(job, "paused") {
            clear_state(job);
            return false;
        }
        let end = window_end(hold_seconds, store);
        let profile = store.clock().profile_zone();
        let natural = job
            .get("next_run_at")
            .and_then(Value::as_str)
            .and_then(|s| parse_aware(s, profile));
        let blocked = natural.is_none_or(|n| n < end);
        let recover = kind == Some("cron")
            && !blocked
            && recover_consumed_fire
            && !crate::jobs::truthy(job.get(STATE_KEY))
            && schedule_cadence_seconds(&schedule, store.clock()).is_some_and(|c| {
                c != 0.0
                    && crate::clock::elapsed_seconds(&natural.expect("not blocked"), &end)
                        >= c / 2.0
            });
        if !blocked && !recover {
            clear_state(job);
            return false;
        }
        let parked = if kind == Some("cron") && blocked && !super::extra_fire::queued(job) {
            compute_next_run(
                &schedule,
                Some(&isoformat(&end)),
                zone_for_job(job),
                store.clock(),
            )
            .unwrap_or_else(|| isoformat(&end))
        } else {
            isoformat(&end)
        };
        if recover {
            job.insert(
                SCHEDULE_EXPR_KEY.into(),
                schedule.get("expr").cloned().unwrap_or(Value::Null),
            );
        } else {
            job.remove(SCHEDULE_EXPR_KEY);
        }
        super::extra_fire::reschedule(job, &parked);
        job.insert(STATE_KEY.into(), Value::String(parked.clone()));
        tracing::warn!(
            "Job '{}': provider usage window closed for {:.0}s — holding fires until {parked} instead of failing on every cadence tick",
            crate::jobs::label(job),
            hold_seconds
        );
        true
    }

    /// The line appended to the one failure alert on entering a hold.
    pub fn hold_notice(job: &Job, hold_seconds: Option<f64>, store: &CronStore) -> String {
        let Some(secs) = hold_seconds.filter(|s| *s != 0.0) else {
            return String::new();
        };
        if !crate::jobs::is_recurring(job) {
            return String::new();
        }
        let end = window_end(secs, store);
        let stamp = match store.clock().profile_zone() {
            Zone::Iana(tz) => end
                .with_timezone(&tz)
                .format("%Y-%m-%d %H:%M %Z")
                .to_string(),
            Zone::Fixed(_) => {
                let off = end.offset().local_minus_utc();
                let z = if off == 0 {
                    "UTC".to_owned()
                } else {
                    format!(
                        "UTC{}{:02}:{:02}",
                        if off < 0 { '-' } else { '+' },
                        off.abs() / 3600,
                        off.abs() / 60 % 60
                    )
                };
                format!("{} {z}", end.format("%Y-%m-%d %H:%M"))
            }
        };
        format!(
            "\nThe provider's usage window is closed for about {:.1}h. This job is held through {stamp} and resumes at the first safe opportunity afterwards; no further alerts are sent while the provider is unavailable.",
            secs / 3600.0
        )
    }
}

/// Bounded automatic re-runs for scheduled fires that provably ran no tools.
pub mod retry {
    use serde_json::{Value, json};

    use crate::clock::{Dt, isoformat, parse_aware, seconds_after};
    use crate::ledger::scheduled_instant;
    use crate::schedule::{compute_next_run, zone_for_job};
    use crate::store::{CronStore, Job};

    pub const STATE_KEY: &str = "unreachable_retry";
    pub const MODEL_UNREACHABLE_CAUSE: &str = "model_unreachable";
    pub const STORAGE_BUSY_CAUSE: &str = "storage_busy";
    pub const RETRY_DELAYS_SECONDS: [i64; 3] = [300, 900, 1800];
    pub const STORAGE_BUSY_RETRY_DELAYS_SECONDS: [i64; 2] = [60, 300];

    fn normalize_cause(cause: Option<&str>) -> &'static str {
        if cause == Some(STORAGE_BUSY_CAUSE) {
            STORAGE_BUSY_CAUSE
        } else {
            MODEL_UNREACHABLE_CAUSE
        }
    }

    fn delays(cause: &str) -> &'static [i64] {
        if cause == STORAGE_BUSY_CAUSE {
            &STORAGE_BUSY_RETRY_DELAYS_SECONDS
        } else {
            &RETRY_DELAYS_SECONDS
        }
    }

    fn state<'a>(job: &'a Job, key: &str) -> Option<&'a Value> {
        job.get(STATE_KEY).and_then(|s| s.get(key))
    }

    fn retry_cause(job: &Job) -> &'static str {
        if crate::jobs::truthy(job.get("_session_storage_busy")) {
            STORAGE_BUSY_CAUSE
        } else if crate::jobs::truthy(job.get("_model_unreachable")) {
            MODEL_UNREACHABLE_CAUSE
        } else {
            normalize_cause(state(job, "cause").and_then(Value::as_str))
        }
    }

    /// `flag_transient_retry_failure`'s gate: a run the re-run cannot repeat is never flagged.
    pub fn may_flag(job: &Job) -> bool {
        !(crate::jobs::truthy(job.get("script"))
            || crate::jobs::truthy(job.get("monitor_script"))
            || crate::jobs::truthy(job.get("monitor_url"))
            || crate::jobs::truthy(job.get("manual_run_prompt"))
            || super::extra_fire::is_extra(job))
    }

    fn attempt(job: &Job) -> usize {
        state(job, "attempt").and_then(Value::as_u64).unwrap_or(0) as usize
    }

    fn ladder_applies(job: &Job, store: &CronStore) -> bool {
        crate::jobs::is_recurring(job)
            && !crate::jobs::state_is(job, "paused")
            && store.settings().retry_unreachable
    }

    fn ladder_instant(
        job: &Job,
        natural: Option<&Dt>,
        now: &Dt,
        cause: &str,
        store: &CronStore,
    ) -> Option<Dt> {
        let d = delays(cause);
        let a = attempt(job);
        if a >= d.len() || !ladder_applies(job, store) {
            return None;
        }
        let at = seconds_after(now, d[a] as f64, store.clock().profile_zone());
        if natural.is_some_and(|n| *n <= at) {
            return None;
        }
        Some(at)
    }

    /// `will_retry`: [`plan_retry`] will park a re-run for this flagged failure.
    pub fn will_retry(job: &Job, store: &CronStore) -> bool {
        let repeat = job.get("repeat");
        let times = repeat.and_then(|r| r.get("times")).and_then(Value::as_i64);
        let completed = repeat
            .and_then(|r| r.get("completed"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let counted = if is_retry_run(job) { 0 } else { 1 };
        if times.is_some_and(|t| t > 0 && completed + counted >= t) {
            return false;
        }
        let now = store.clock().now();
        let natural = compute_next_run(
            job.get("schedule").unwrap_or(&Value::Null),
            Some(&isoformat(&now)),
            zone_for_job(job),
            store.clock(),
        )
        .and_then(|s| parse_aware(&s, store.clock().profile_zone()));
        let Some(natural) = natural else { return false };
        ladder_instant(job, Some(&natural), &now, retry_cause(job), store).is_some()
    }

    pub fn clear_state(job: &mut Job) {
        job.remove(STATE_KEY);
    }

    /// The exact ladder instant parked by [`plan_retry`].
    pub fn is_retry_fire(job: &Job, next_run: &str) -> bool {
        state(job, "at").and_then(Value::as_str) == Some(next_run)
            && state(job, "expr").unwrap_or(&Value::Null)
                == job
                    .get("schedule")
                    .and_then(|s| s.get("expr"))
                    .unwrap_or(&Value::Null)
    }

    /// This dispatch fired the parked ladder instant (its occurrence already counted).
    pub fn is_retry_run(job: &Job) -> bool {
        let Some(instant) = job.get("_scheduled_instant").and_then(Value::as_str) else {
            return false;
        };
        scheduled_instant(state(job, "at").and_then(Value::as_str)).as_deref() == Some(instant)
    }

    /// `plan_retry`: pull `next_run_at` earlier to the ladder instant. True when scheduled.
    pub fn plan_retry(job: &mut Job, cause: &str, store: &CronStore) -> bool {
        let cause = normalize_cause(Some(cause));
        let d = delays(cause);
        let profile = store.clock().profile_zone();
        let natural = job
            .get("next_run_at")
            .and_then(Value::as_str)
            .and_then(|s| parse_aware(s, profile));
        let now = store.clock().now();
        let a = attempt(job);
        let Some(at) = ladder_instant(job, natural.as_ref(), &now, cause, store) else {
            if a >= d.len() && ladder_applies(job, store) {
                let next = job
                    .get("next_run_at")
                    .and_then(Value::as_str)
                    .unwrap_or("None")
                    .to_owned();
                tracing::warn!(
                    "Job '{}': {} after {a} automatic re-runs — waiting for the scheduled occurrence at {}",
                    crate::jobs::label(job),
                    if cause == STORAGE_BUSY_CAUSE {
                        "session storage still busy"
                    } else {
                        "model unreachable"
                    },
                    next
                );
            }
            clear_state(job);
            return false;
        };
        let at = isoformat(&at);
        let expr = job
            .get("schedule")
            .and_then(|s| s.get("expr"))
            .cloned()
            .unwrap_or(Value::Null);
        job.insert(
            STATE_KEY.into(),
            json!({"attempt": a + 1, "at": at, "expr": expr, "cause": cause}),
        );
        job.insert("next_run_at".into(), Value::String(at.clone()));
        if !crate::jobs::state_is(job, "paused") {
            job.insert("state".into(), Value::String("scheduled".into()));
        }
        tracing::info!(
            "Job '{}': {} — automatic re-run {}/{} in {}s (at {at})",
            crate::jobs::label(job),
            if cause == STORAGE_BUSY_CAUSE {
                "session storage busy before any tool ran"
            } else {
                "model unreachable with zero API calls"
            },
            a + 1,
            d.len(),
            d[a]
        );
        true
    }
}
