//! The due scan (`cron/jobs.py::get_due_jobs`, `cron/missed_runs.py`, `cron/occurrences.py`
//! pending slots, `cron/dispatch_hold.py`): decides which jobs fire this tick and persists every
//! repair it makes (missing `next_run_at`, timezone migrations, stale-error re-arms, catch-up
//! fast-forwards, retired one-shots, run claims and dispatch stamps).

use hermes_core::config::truthy;
use std::collections::HashSet;
use std::path::Path;

use serde_json::{Value, json};

use crate::Result;
use crate::clock::{Dt, PyDateTime, Zone, elapsed_seconds, fromisoformat, isoformat, parse_aware};
use crate::jobs::{
    FIRE_CLAIM_TTL_SECONDS, SKIP_MISSED_RESUMED_AT, apply_skill_fields, claim_is_live,
    is_recoverable_error_job, is_terminal_job, job_id, label, oneshot_run_claim_ttl_seconds,
    schedule_kind, text, write_missed, write_wedged,
};
use crate::ledger::{self, completed_occurrence, scheduled_instant};
use crate::policy::{quota_hold, retry};
use crate::schedule::{
    ONESHOT_GRACE_SECONDS, STALE_CRON_EXPR_EDIT, STALE_CRON_TIMEZONE_MIGRATION,
    classify_dispatch_lateness, classify_stale_cron_next_run, compute_grace_seconds,
    compute_next_run, grace_seconds_override, recoverable_oneshot_run_at, schedule_cadence_seconds,
    zone_for_job,
};
use crate::store::{CronStore, Job};

/// Counting walks the schedule slot by slot; a once-a-minute job off for a month stops here.
pub const MAX_COUNTED_SLOTS: u64 = 1000;

/// A deferred ledger write, emitted only once the scan's save landed.
enum OnSaved {
    Missed {
        job_id: String,
        count: u64,
        first: String,
        detail: String,
    },
    CatchUp,
}

struct Scan<'a> {
    store: &'a CronStore,
    raw: Vec<Job>,
    now: Dt,
    needs_save: bool,
    removed: HashSet<String>,
    on_saved: Vec<OnSaved>,
}

impl Scan<'_> {
    fn find(&mut self, id: &str) -> Option<&mut Job> {
        self.raw
            .iter_mut()
            .find(|j| j.get("id").and_then(Value::as_str) == Some(id))
    }

    fn persist(&mut self, id: &str, fields: &[(&str, Value)]) {
        if let Some(rj) = self.find(id) {
            for (k, v) in fields {
                rj.insert((*k).to_owned(), v.clone());
            }
            self.needs_save = true;
        }
    }

    fn retire(&mut self, id: &str) {
        let before = self.raw.len();
        self.raw
            .retain(|j| j.get("id").and_then(Value::as_str) != Some(id));
        if self.raw.len() != before {
            self.removed.insert(id.to_owned());
            self.needs_save = true;
        }
    }

    fn zone(&self) -> Zone {
        self.store.clock().profile_zone()
    }
}

/// `_normalize_due_scan_records`: repair ids, schedules and timestamps the scan keys off.
fn normalize_records(raw: &mut [Job], zone: Zone) -> bool {
    let mut changed = false;
    for rj in raw.iter_mut() {
        if !rj.get("id").is_some_and(truthy) {
            let id = rj.shift_remove("job_id").filter(truthy).unwrap_or_else(|| {
                Value::String(uuid::Uuid::new_v4().simple().to_string()[..12].to_owned())
            });
            rj.insert("id".into(), id);
            changed = true;
        }
        if !rj.get("schedule").is_some_and(Value::is_object) {
            rj.insert("schedule".into(), json!({}));
            changed = true;
        }
        for key in ["next_run_at", "last_run_at"] {
            let bad = match rj.get(key) {
                None | Some(Value::Null) => false,
                Some(Value::String(s)) => parse_aware(s, zone).is_none(),
                Some(_) => true,
            };
            if bad {
                rj.shift_remove(key);
                changed = true;
            }
        }
    }
    changed
}

/// `_sweep_completed_oneshots`: prune completed one-shots past `cron.completed_retention_days`.
fn sweep_completed(scan: &mut Scan<'_>) -> bool {
    let days = scan.store.settings().completed_retention_days;
    if days <= 0.0 {
        return false;
    }
    let cutoff = scan.now - chrono::Duration::milliseconds((days * 86_400_000.0) as i64);
    let zone = scan.zone();
    let mut removed = Vec::new();
    scan.raw.retain(|rj| {
        let prune = rj.get("state").and_then(Value::as_str) == Some("completed")
            && schedule_kind(rj) == Some("once")
            && rj
                .get("last_run_at")
                .and_then(Value::as_str)
                .and_then(|s| parse_aware(s, zone))
                .is_some_and(|d| d < cutoff);
        if prune {
            tracing::info!(
                "Job '{}': pruning completed one-shot record (finished {}, retention {days:.1} days)",
                label(rj),
                text(rj, "last_run_at")
            );
            removed.push(job_id(rj));
        }
        !prune
    });
    let any = !removed.is_empty();
    scan.removed.extend(removed);
    any
}

/// `occurrences.unclaimed_pending_slot`.
fn unclaimed_pending_slot(job: &Job, scan: &Scan<'_>) -> Option<String> {
    let pending = job.get("pending_slot")?.as_object()?;
    let slot = pending.get("scheduled_at")?.as_str()?;
    if !crate::jobs::is_recurring(job) || fromisoformat(slot).is_err() {
        return None;
    }
    if scan.store.is_job_running(&job_id(job)) {
        return None;
    }
    let mine =
        pending.get("by").and_then(Value::as_str) == Some(crate::procs::machine_id().as_str());
    if !mine
        && claim_is_live(
            job.get("pending_slot"),
            &scan.now,
            FIRE_CLAIM_TTL_SECONDS,
            scan.store,
        )
    {
        return None;
    }
    Some(slot.to_owned())
}

fn restore_unclaimed_slot(job: &mut Job, scan: &mut Scan<'_>) -> Option<String> {
    let slot = unclaimed_pending_slot(job, scan)?;
    tracing::warn!(
        "Job '{}' ({}): occurrence {slot} was taken off the schedule but never claimed (scheduler stopped before dispatch); restoring it as the due instant (was {}).",
        label(job),
        job_id(job),
        text(job, "next_run_at")
    );
    job.insert("next_run_at".into(), Value::String(slot.clone()));
    job.shift_remove("pending_slot");
    let id = job_id(job);
    if let Some(rj) = scan.find(&id) {
        rj.shift_remove("pending_slot");
    }
    scan.persist(&id, &[("next_run_at", Value::String(slot.clone()))]);
    Some(slot)
}

/// `_recover_missing_next_run`.
fn recover_missing_next_run(job: &mut Job, scan: &mut Scan<'_>) -> Option<String> {
    let schedule = job.get("schedule").cloned().unwrap_or(Value::Null);
    let zone = zone_for_job(job);
    let last = job
        .get("last_run_at")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut next = recoverable_oneshot_run_at(
        &schedule,
        &scan.now,
        last.as_deref(),
        zone,
        scan.store.clock(),
    );
    let mut kind = next.as_ref().map(|_| "one-shot".to_owned());
    if next.is_none() && crate::jobs::is_recurring(job) {
        next = compute_next_run(
            &schedule,
            Some(&isoformat(&scan.now)),
            zone,
            scan.store.clock(),
        );
        kind = schedule_kind(job).map(str::to_owned);
    }
    let next = next?;
    tracing::info!(
        "Job '{}' had no next_run_at; recovering {} run at {next}",
        label(job),
        kind.unwrap_or_default()
    );
    let mut fields = vec![("next_run_at", Value::String(next.clone()))];
    if is_recoverable_error_job(job) {
        fields.push(("state", json!("scheduled")));
    }
    for (k, v) in &fields {
        job.insert((*k).to_owned(), v.clone());
    }
    scan.persist(&job_id(job), &fields);
    Some(next)
}

fn self_disable_half_paused(job: &Job, scan: &mut Scan<'_>) {
    let id = job_id(job);
    tracing::error!(
        "Job '{}' ({id}) has pause markers while enabled=true; self-disabling so it cannot fire (pause must be authoritative).",
        label(job)
    );
    let now = isoformat(&scan.now);
    if let Some(rj) = scan.find(&id) {
        rj.insert("enabled".into(), Value::Bool(false));
        rj.insert("state".into(), json!("paused"));
        if !rj.get("paused_at").is_some_and(truthy) {
            rj.insert("paused_at".into(), Value::String(now));
        }
        if !rj.get("paused_reason").is_some_and(truthy) {
            rj.insert(
                "paused_reason".into(),
                json!("auto-disabled: enabled+paused contradiction"),
            );
        }
        scan.needs_save = true;
    }
}

struct DueJob {
    next_run: String,
    raw_dt: Dt,
    dt: Dt,
}

fn recompute_next(job: &Job, scan: &Scan<'_>) -> Option<String> {
    compute_next_run(
        job.get("schedule").unwrap_or(&Value::Null),
        Some(&isoformat(&scan.now)),
        zone_for_job(job),
        scan.store.clock(),
    )
}

/// `_job_is_stale_error_recurring`.
fn is_stale_error_recurring(job: &Job, scan: &Scan<'_>) -> bool {
    if job.get("last_status").and_then(Value::as_str) != Some("error") {
        return false;
    }
    let store = scan.store;
    if quota_hold::hold_active(job, &scan.now, store) || store.is_job_running(&job_id(job)) {
        return false;
    }
    if claim_is_live(
        job.get("fire_claim"),
        &scan.now,
        FIRE_CLAIM_TTL_SECONDS,
        store,
    ) {
        return false;
    }
    let zone = scan.zone();
    let Some(mut last) = job
        .get("last_run_at")
        .and_then(Value::as_str)
        .and_then(|s| parse_aware(s, zone))
    else {
        return false;
    };
    if let Some(resumed) = job
        .get(SKIP_MISSED_RESUMED_AT)
        .and_then(Value::as_str)
        .and_then(|s| parse_aware(s, zone))
        && resumed > last
    {
        last = resumed;
    }
    let age = elapsed_seconds(&scan.now, &last);
    if age < 0.0 {
        return false;
    }
    let schedule = job.get("schedule").cloned().unwrap_or(Value::Null);
    let grace = compute_grace_seconds(&schedule, None, store.clock()) as f64;
    let cadence = schedule_cadence_seconds(&schedule, store.clock()).unwrap_or(grace);
    age > cadence + grace
}

/// `_rearm_stale_error_recurring`: returns the effective due instant.
fn rearm_stale_error(job: &mut Job, d: &DueJob, scan: &mut Scan<'_>) -> Dt {
    if !(crate::jobs::is_recurring(job) && d.dt > scan.now && is_stale_error_recurring(job, scan)) {
        return d.dt;
    }
    let (next, next_dt) = if schedule_kind(job) == Some("interval") {
        (isoformat(&scan.now), Some(scan.now))
    } else {
        let n = recompute_next(job, scan);
        let dt = n.as_deref().and_then(|s| parse_aware(s, scan.zone()));
        (n.unwrap_or_default(), dt)
    };
    let Some(next_dt) = next_dt.filter(|n| !next.is_empty() && *n < d.dt) else {
        return d.dt;
    };
    let id = job_id(job);
    tracing::warn!(
        "cron.persisted_error.recovered job='{}' id={id} — recurring job wedged in stale last_status=error without re-firing for a full cadence; re-arming next_run_at to {next} so it re-dispatches without force-run/resume",
        label(job)
    );
    scan.store.append_telemetry(
        "persisted_error_recoveries.jsonl",
        &json!({"job_id": job.get("id"), "name": if job.get("name").is_some_and(truthy) { job["name"].clone() } else { job["id"].clone() },
                "previous_next_run_at": d.next_run, "rearmed_at": isoformat(&scan.now)}),
    );
    job.insert("next_run_at".into(), Value::String(next.clone()));
    scan.persist(&id, &[("next_run_at", Value::String(next))]);
    next_dt
}

/// `_reanchor_stale_cron`: true when re-anchored without firing.
fn reanchor_stale_cron(job: &Job, d: &DueJob, scan: &mut Scan<'_>) -> bool {
    let schedule = job.get("schedule").cloned().unwrap_or(Value::Null);
    let class = classify_stale_cron_next_run(&schedule, &d.raw_dt, &d.dt);
    if class == STALE_CRON_EXPR_EDIT {
        if quota_hold::is_recovery_fire(job, &d.next_run) || retry::is_retry_fire(job, &d.next_run)
        {
            tracing::info!(
                "cron.off_lattice_fire job='{}' id={} at={}",
                label(job),
                job_id(job),
                d.next_run
            );
            return false;
        }
        let new = recompute_next(job, scan);
        tracing::info!(
            "Job '{}' next_run_at {} does not match its current cron expression {:?} (direct jobs.json edit?); re-anchoring to {} without firing.",
            label(job),
            d.next_run,
            schedule.get("expr"),
            new.as_deref().unwrap_or("None")
        );
        if let Some(n) = new {
            scan.persist(&job_id(job), &[("next_run_at", Value::String(n))]);
        }
        return true;
    }
    if class == STALE_CRON_TIMEZONE_MIGRATION {
        tracing::warn!(
            "cron.timezone_migration.catch_up job='{}' id={} stored={} normalized={} — firing the due run instead of re-anchoring past it.",
            label(job),
            job_id(job),
            d.next_run,
            isoformat(&d.dt)
        );
        scan.store.append_telemetry(
            "timezone_migration_catchups.jsonl",
            &json!({"job_id": job.get("id"), "name": if job.get("name").is_some_and(truthy) { job["name"].clone() } else { job["id"].clone() },
                    "expr": schedule.get("expr"), "stored_next_run_at": isoformat(&d.raw_dt),
                    "normalized_next_run_at": isoformat(&d.dt), "fired_at": isoformat(&scan.now)}),
        );
    }
    false
}

/// `missed_runs.job_catches_up`.
fn job_catches_up(job: &Job, store: &CronStore) -> bool {
    if let Some(Value::Bool(b)) = job.get("catch_up") {
        return *b;
    }
    if schedule_kind(job) == Some("once") {
        return false;
    }
    if grace_seconds_override(job.get("grace_minutes")).is_some() {
        return false;
    }
    store.settings().catch_up_missed
}

/// `missed_runs.count_missed_slots`.
fn count_missed_slots(job: &Job, first: &str, scan: &Scan<'_>) -> u64 {
    let schedule = job.get("schedule").cloned().unwrap_or(Value::Null);
    let (mut count, mut cursor) = (0, Some(first.to_owned()));
    while let Some(c) = cursor.take() {
        if count >= MAX_COUNTED_SLOTS {
            break;
        }
        match parse_aware(&c, scan.zone()) {
            Some(at) if at <= scan.now => {}
            _ => break,
        }
        count += 1;
        let following =
            compute_next_run(&schedule, Some(&c), zone_for_job(job), scan.store.clock());
        cursor = following.filter(|f| *f != c);
    }
    count
}

fn book_missed(
    scan: &mut Scan<'_>,
    job: &Job,
    count: u64,
    first: &str,
    detail: String,
    capped: bool,
) {
    let detail = if capped {
        format!("{detail}; counting stopped at {MAX_COUNTED_SLOTS}")
    } else {
        detail
    };
    scan.on_saved.push(OnSaved::Missed {
        job_id: job_id(job),
        count,
        first: first.to_owned(),
        detail,
    });
}

/// `fast_forward_missed_recurring`: re-anchor accumulated misses; true when catch-up is off.
fn fast_forward_missed(job: &Job, d: &DueJob, grace: i64, scan: &mut Scan<'_>) -> bool {
    if elapsed_seconds(&scan.now, &d.dt) <= grace as f64 {
        return false;
    }
    let Some(new) = recompute_next(job, scan) else {
        return false;
    };
    scan.persist(&job_id(job), &[("next_run_at", Value::String(new.clone()))]);
    let missed = count_missed_slots(job, &d.next_run, scan);
    let capped = missed >= MAX_COUNTED_SLOTS;
    let new_future = parse_aware(&new, scan.zone()).is_some_and(|n| n > scan.now);
    if new_future && !job_catches_up(job, scan.store) {
        tracing::info!(
            "Job '{}' missed its scheduled time ({}, grace={grace}s). Skipping {missed} missed occurrence(s) because catch-up is off for this job; next run: {new}",
            label(job),
            d.next_run
        );
        book_missed(
            scan,
            job,
            missed,
            &d.next_run,
            format!("skipped, catch-up off; next run {new}"),
            capped,
        );
        return true;
    }
    tracing::info!(
        "Job '{}' missed its scheduled time ({}, grace={grace}s). Running now; next run provisionally set to: {new} (re-anchored on completion)",
        label(job),
        d.next_run
    );
    scan.on_saved.push(OnSaved::CatchUp);
    if missed > 1 {
        book_missed(
            scan,
            job,
            missed - 1,
            &d.next_run,
            "collapsed into one catch-up run".into(),
            capped,
        );
    }
    false
}

// --- dispatch hold (cron/dispatch_hold.py) ---

const HOLD_FILE: &str = "dispatch_held.json";
pub const TICK_SLACK_SECONDS: f64 = 60.0;
pub const MAX_EXTENSION_SECONDS: f64 = 1800.0;

fn read_hold(cron_dir: &Path) -> Option<(f64, f64)> {
    let v: Value =
        serde_json::from_str(&hermes_core::fsutil::read_utf8_sig(&cron_dir.join(HOLD_FILE)).ok()?)
            .ok()?;
    Some((v.get("since")?.as_f64()?, v.get("last")?.as_f64()?))
}

/// `grace_starts_at`: a one-shot due during a drain hold starts its grace at the hold's end.
pub fn grace_starts_at(cron_dir: &Path, due_at: f64, grace: f64) -> f64 {
    match read_hold(cron_dir) {
        Some((since, last))
            if since - grace <= due_at
                && due_at <= last + TICK_SLACK_SECONDS
                && due_at >= last - MAX_EXTENSION_SECONDS =>
        {
            due_at.max(last + TICK_SLACK_SECONDS)
        }
        _ => due_at,
    }
}

impl CronStore {
    /// `note_held`: this tick skipped dispatch because a gateway drain holds it.
    pub fn note_dispatch_held(&self, now_epoch: f64) {
        let since = match read_hold(self.cron_dir()) {
            Some((since, last)) if now_epoch - last <= 2.0 * TICK_SLACK_SECONDS => since,
            _ => now_epoch,
        };
        if self.ensure_dirs().is_ok() {
            let _ = hermes_core::fsutil::atomic_write(
                &self.cron_dir().join(HOLD_FILE),
                serde_json::to_string(&json!({"since": since, "last": now_epoch}))
                    .unwrap_or_default()
                    .as_bytes(),
                hermes_core::fsutil::Mode::PreserveOr(0o600),
            );
        }
    }
}

/// `retire_expired_oneshot`: true when the one-shot must not fire this tick.
fn retire_expired_oneshot(job: &Job, d: &DueJob, scan: &mut Scan<'_>) -> bool {
    let grace = ONESHOT_GRACE_SECONDS as f64;
    if elapsed_seconds(&scan.now, &d.dt) <= grace {
        return false;
    }
    let claimed =
        job.get("run_claim").is_some_and(truthy) || job.get("fire_claim").is_some_and(truthy);
    let due_at = d.dt.timestamp() as f64;
    let start = if claimed {
        due_at
    } else {
        grace_starts_at(scan.store.cron_dir(), due_at, grace)
    };
    if scan.now.timestamp() as f64 - start <= grace {
        return false;
    }
    if job_catches_up(job, scan.store) {
        tracing::info!(
            "Job '{}' missed its one-shot time {}; firing it once now (catch_up on).",
            label(job),
            d.next_run
        );
        return false;
    }
    // ponytail: store-outage coverage (cron/store_health.py) is not ported: a one-shot due while
    // the store was unwritable is retired like any other miss. Upgrade path: port store_health.
    let claim = job.get("run_claim");
    if claim.and_then(|c| c.get("outage")).is_some_and(truthy)
        && !job.get("fire_claim").is_some_and(truthy)
    {
        return false;
    }
    if !(claim.is_some_and(truthy) || job.get("fire_claim").is_some_and(truthy)) {
        write_missed(scan.store, job, &d.next_run);
        scan.retire(&job_id(job));
        book_missed(
            scan,
            job,
            1,
            &d.next_run,
            "one-shot past its grace window; catch-up off".into(),
            false,
        );
    }
    true
}

/// `_oneshot_dispatch_limit_reached`.
fn oneshot_dispatch_limit_reached(job: &Job, scan: &mut Scan<'_>) -> bool {
    let rep = job.get("repeat");
    let times = rep.and_then(|r| r.get("times")).and_then(Value::as_i64);
    let completed = rep
        .and_then(|r| r.get("completed"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let Some(times) = times.filter(|t| *t > 0 && completed >= *t) else {
        return false;
    };
    let name = label(job);
    if scan.store.is_job_running(&job_id(job)) {
        tracing::info!(
            "Job '{name}': dispatch limit reached ({completed}/{times}) but its run is still in flight in this process — keeping entry"
        );
        return true;
    }
    if job.get("last_run_at").is_some_and(|v| !v.is_null()) {
        tracing::warn!(
            "Job '{name}': one-shot dispatch limit reached ({completed}/{times}) on a record that already completed a run (last_run_at={}) — removing it WITHOUT firing.",
            text(job, "last_run_at")
        );
    } else {
        tracing::info!(
            "Job '{name}': one-shot dispatch limit reached ({completed}/{times}) — removing stale due entry"
        );
    }
    scan.retire(&job_id(job));
    write_wedged(scan.store, job);
    true
}

/// `_evaluate_due_job`: whether one enabled, non-terminal job fires this tick.
fn evaluate(job: &mut Job, scan: &mut Scan<'_>, run_claim_ttl: f64) -> bool {
    let now = scan.now;
    if schedule_kind(job) == Some("once")
        && claim_is_live(job.get("run_claim"), &now, run_claim_ttl, scan.store)
    {
        return false;
    }
    let next_run = restore_unclaimed_slot(job, scan)
        .or_else(|| {
            job.get("next_run_at")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| recover_missing_next_run(job, scan));
    let Some(next_run) = next_run else {
        return false;
    };
    let zone = zone_for_job(job);
    let Ok(parsed) = fromisoformat(&next_run) else {
        return false;
    };
    // A naive stored value keeps its own wall clock and never takes the offset-repair path.
    let (raw_dt, raw_naive) = match parsed {
        PyDateTime::Aware(a) => (a, false),
        PyDateTime::Naive(n) => (
            Zone::Fixed(chrono::FixedOffset::east_opt(0).expect("utc")).attach(n, 0),
            true,
        ),
    };
    let dt = crate::clock::ensure_aware(parsed, zone.map_or_else(|| scan.zone(), Zone::Iana));
    let mut d = DueJob {
        next_run: next_run.clone(),
        raw_dt,
        dt,
    };
    let kind = schedule_kind(job).map(str::to_owned);
    let recurring = matches!(kind.as_deref(), Some("cron" | "interval"));
    let manual = job.get("manual_run_at").and_then(Value::as_str) == Some(next_run.as_str());
    let id = job_id(job);

    if !manual && completed_occurrence(scan.store, job, Some(&next_run)) {
        if recurring && let Some(n) = recompute_next(job, scan) {
            scan.persist(&id, &[("next_run_at", Value::String(n))]);
        }
        return false;
    }
    if kind.as_deref() == Some("cron") && !manual && zone.is_none() && !raw_naive {
        // `_repair_timezone_shifted_cron`: an old offset made the slot look due early.
        let raw_off = d.raw_dt.offset().local_minus_utc();
        if d.dt <= now
            && raw_off != now.offset().local_minus_utc()
            && d.raw_dt.naive_local() > now.naive_local()
            && let Some(n) = recompute_next(job, scan)
        {
            tracing::info!(
                "Job '{}' next_run_at offset changed. Recomputing cron run to preserve local wall-clock intent: {n}",
                label(job)
            );
            scan.persist(&id, &[("next_run_at", Value::String(n))]);
            return false;
        }
    }
    d.dt = rearm_stale_error(job, &d, scan);
    if d.dt > now {
        return false;
    }
    job.insert(
        "_scheduled_instant".into(),
        if manual {
            Value::Null
        } else {
            scheduled_instant(job.get("next_run_at").and_then(Value::as_str))
                .map_or(Value::Null, Value::String)
        },
    );
    if !manual && kind.as_deref() == Some("cron") && reanchor_stale_cron(job, &d, scan) {
        return false;
    }
    let grace = compute_grace_seconds(
        job.get("schedule").unwrap_or(&Value::Null),
        job.get("grace_minutes"),
        scan.store.clock(),
    );
    if !manual && recurring && fast_forward_missed(job, &d, grace, scan) {
        return false;
    }
    if kind.as_deref() == Some("once") {
        if retire_expired_oneshot(job, &d, scan) || oneshot_dispatch_limit_reached(job, scan) {
            return false;
        }
        let mut claim = json!({"at": isoformat(&now), "by": crate::procs::machine_id()});
        if elapsed_seconds(&now, &d.dt) > ONESHOT_GRACE_SECONDS as f64 {
            claim["outage"] = Value::Bool(true);
        }
        job.insert("run_claim".into(), claim.clone());
        scan.persist(&id, &[("run_claim", claim)]);
    }
    if !manual && recurring {
        let lateness = elapsed_seconds(&now, &d.dt).max(0.0);
        let stamp = json!({
            "scheduled_at": next_run,
            "dispatched_at": isoformat(&now),
            "lateness_seconds": (lateness * 10.0).round() / 10.0,
            "kind": classify_dispatch_lateness(lateness, grace),
        });
        job.insert("last_dispatch".into(), stamp.clone());
        let pending = json!({"scheduled_at": next_run, "at": isoformat(&now), "by": crate::procs::machine_id()});
        scan.persist(&id, &[("last_dispatch", stamp), ("pending_slot", pending)]);
    }
    true
}

impl CronStore {
    /// `get_due_jobs`: every job due now (dispatch snapshots), persisting the scan's repairs.
    pub fn get_due_jobs(&self) -> Result<Vec<Job>> {
        let mut txn = self.lock_jobs()?;
        let raw = txn.load()?;
        let mut scan = Scan {
            store: self,
            raw,
            now: self.clock().now(),
            needs_save: false,
            removed: HashSet::new(),
            on_saved: Vec::new(),
        };
        let zone = scan.zone();
        scan.needs_save = normalize_records(&mut scan.raw, zone);
        let mut jobs: Vec<Job> = scan.raw.iter().map(apply_skill_fields).collect();
        let run_claim_ttl = oneshot_run_claim_ttl_seconds(self);
        if sweep_completed(&mut scan) {
            scan.needs_save = true;
            jobs.retain(|j| !scan.removed.contains(&job_id(j)));
        }
        let mut due = Vec::new();
        for mut job in jobs {
            if is_terminal_job(&job) && !is_recoverable_error_job(&job) {
                continue;
            }
            if !job.get("enabled").is_none_or(truthy) {
                continue;
            }
            if text(&job, "state").trim() == "paused" || job.get("paused_at").is_some_and(truthy) {
                self_disable_half_paused(&job, &mut scan);
                continue;
            }
            if evaluate(&mut job, &mut scan, run_claim_ttl) {
                due.push(job);
            }
        }
        if scan.needs_save {
            let removed: Vec<String> = scan.removed.iter().cloned().collect();
            match txn.save(std::mem::take(&mut scan.raw), &removed, false) {
                Ok(()) => {}
                Err(crate::CronError::Io(e)) => {
                    tracing::warn!("due-scan repairs not persisted: {e}");
                    return Ok(due);
                }
                Err(e) => return Err(e),
            }
        }
        drop(txn);
        for emit in scan.on_saved {
            match emit {
                OnSaved::CatchUp => self.record_catch_up_occurrence(),
                OnSaved::Missed {
                    job_id,
                    count,
                    first,
                    detail,
                } => {
                    if let Err(e) = ledger::record_missed_occurrences(
                        self,
                        &job_id,
                        count,
                        Some(&first),
                        &detail,
                    ) {
                        tracing::warn!(
                            "Job '{job_id}': could not book its missed occurrences: {e}"
                        );
                    }
                }
            }
        }
        Ok(due)
    }
}
