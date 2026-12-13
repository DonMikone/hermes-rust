//! Owner-side maintenance mutations (only the owner writes `state.db` and `cron/*`): bulk session
//! delete / prune / delete-empty / import and cron job CRUD through the owner's [`CronStore`].
//! Upstream runs these in the dashboard process (`hermes_cli/web_server*.py`); hermes-rs routes
//! them to the owner as canonical-style methods so the dashboard stays read-only.

use crate::authority::{Authority, RpcError};
use hermes_cron::CronStore;
use hermes_cron::jobs::CreateJob;
use serde_json::{Map, Value, json};

type Rpc = Result<Value, RpcError>;

fn failed(msg: impl std::fmt::Display) -> RpcError {
    let mut e = RpcError::refusal("operation_failed");
    e.message = msg.to_string();
    e
}

fn store(a: &Authority) -> Result<&hermes_state::Store, RpcError> {
    a.store
        .as_deref()
        .ok_or_else(|| failed("Session database not available."))
}

fn s(p: &Map<String, Value>, k: &str) -> Option<String> {
    p.get(k)
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|v| !v.is_empty())
}

/// `Some(result)` when `method` is a maintenance method; `control` is the caller's
/// `session:control` verdict, required before any of them runs.
pub fn dispatch(
    a: &Authority,
    method: &str,
    p: &Map<String, Value>,
    control: Result<(), RpcError>,
) -> Option<Rpc> {
    const METHODS: &[&str] = &[
        "sessions.bulk_delete",
        "sessions.prune",
        "sessions.delete_empty",
        "sessions.import",
        "cron.create",
        "cron.update",
        "cron.pause",
        "cron.resume",
        "cron.trigger",
        "cron.remove",
        "cron.rearm",
        "cron.cancel",
    ];
    if !METHODS.contains(&method) {
        return None;
    }
    if let Err(e) = control {
        return Some(Err(e));
    }
    Some(match method {
        "sessions.bulk_delete" => bulk_delete(a, p),
        "sessions.prune" => prune(a, p),
        "sessions.delete_empty" => delete_empty(a),
        "sessions.import" => import(a, p),
        "cron.create" | "cron.update" | "cron.pause" | "cron.resume" | "cron.trigger"
        | "cron.remove" | "cron.rearm" => cron(a, method, p),
        "cron.cancel" => cron_cancel(a, p),
        _ => return None,
    })
}

/// Ids of live sessions running a turn here (never deleted under them).
fn running(a: &Authority, ids: &[String]) -> Vec<String> {
    ids.iter()
        .filter(|id| a.find_session(id).is_some_and(|l| a.handle_running(&l)))
        .cloned()
        .collect()
}

fn delete_ids(a: &Authority, ids: Vec<String>) -> Result<(usize, Vec<String>), RpcError> {
    let busy = running(a, &ids);
    let ids: Vec<String> = ids.into_iter().filter(|i| !busy.contains(i)).collect();
    for id in &ids {
        a.close_session(id);
    }
    let (n, _removed, guarded) = store(a)?
        .delete_sessions(&ids, false, true)
        .map_err(failed)?;
    Ok((n, busy.into_iter().chain(guarded).collect()))
}

/// `sessions.bulk_delete {ids}` → `{deleted, skipped_active}`.
fn bulk_delete(a: &Authority, p: &Map<String, Value>) -> Rpc {
    let ids: Vec<String> = p
        .get("ids")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::refusal("invalid_params"))?
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let (deleted, skipped) = delete_ids(a, ids)?;
    Ok(json!({"deleted": deleted, "skipped_active": skipped}))
}

fn select_ids(a: &Authority, sql: &str, arg: Option<f64>) -> Result<Vec<String>, RpcError> {
    let sql = sql.to_string();
    store(a)?
        .read(move |c| {
            let mut st = c.prepare(&sql)?;
            let rows = st.query_map(rusqlite::params_from_iter(arg), |r| r.get::<_, String>(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .map_err(failed)
}

/// `sessions.prune {older_than_days}` → `{removed, skipped_open}`: ended, unpinned sessions
/// started before the cutoff.
fn prune(a: &Authority, p: &Map<String, Value>) -> Rpc {
    let days = p
        .get("older_than_days")
        .and_then(Value::as_f64)
        .filter(|d| *d >= 0.0)
        .ok_or_else(|| RpcError::refusal("invalid_params"))?;
    let cutoff = hermes_state::now() - days * 86_400.0;
    let ids = select_ids(
        a,
        "SELECT id FROM sessions WHERE ended_at IS NOT NULL AND pinned = 0 AND started_at < ?1",
        Some(cutoff),
    )?;
    let open = select_ids(
        a,
        "SELECT id FROM sessions WHERE ended_at IS NULL AND pinned = 0 AND started_at < ?1",
        Some(cutoff),
    )?;
    let (removed, _) = delete_ids(a, ids)?;
    Ok(json!({"removed": removed, "skipped_open": open.len()}))
}

/// `sessions.delete_empty` → `{deleted}`: ended, unarchived sessions without messages.
fn delete_empty(a: &Authority) -> Rpc {
    let ids = select_ids(
        a,
        "SELECT s.id FROM sessions s WHERE s.ended_at IS NOT NULL AND s.archived = 0 \
         AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.session_id = s.id)",
        None,
    )?;
    let (deleted, _) = delete_ids(a, ids)?;
    Ok(json!({"deleted": deleted}))
}

/// `sessions.import {sessions:[{id,source,title,model,ended_at?,end_reason?,messages}]}`.
fn import(a: &Authority, p: &Map<String, Value>) -> Rpc {
    let items = p
        .get("sessions")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::refusal("invalid_params"))?;
    let st = store(a)?;
    let (mut imported, mut skipped, mut errors) = (Vec::new(), Vec::new(), Vec::new());
    for item in items {
        let Some(o) = item.as_object() else {
            errors.push(json!({"id": Value::Null, "error": "session must be an object"}));
            continue;
        };
        let Some(id) = s(o, "id") else {
            errors.push(json!({"id": Value::Null, "error": "missing id"}));
            continue;
        };
        if st.get_session(&id).ok().flatten().is_some() {
            skipped.push(id);
            continue;
        }
        let new = hermes_state::NewSession {
            id: id.clone(),
            source: s(o, "source").unwrap_or_else(|| "cli".into()),
            model: s(o, "model"),
            ..Default::default()
        };
        let res = (|| -> hermes_state::Result<()> {
            st.create_session_with_title(&new, s(o, "title").as_deref())?;
            for m in o
                .get("messages")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(mut rec) = m.as_object().cloned() {
                    st.append_message(&id, &mut rec)?;
                }
            }
            if o.get("ended_at").is_some_and(|v| !v.is_null()) || o.contains_key("end_reason") {
                st.end_session(
                    &id,
                    &s(o, "end_reason").unwrap_or_else(|| "imported".into()),
                )?;
            }
            Ok(())
        })();
        match res {
            Ok(()) => imported.push(id),
            Err(e) => {
                let _ = st.delete_sessions(std::slice::from_ref(&id), false, false);
                errors.push(json!({"id": id, "error": e.to_string()}));
            }
        }
    }
    Ok(json!({
        "imported": imported.len(), "skipped": skipped.len(), "detached": 0,
        "imported_ids": imported, "skipped_ids": skipped, "errors": errors,
    }))
}

fn opt(v: Option<&Value>) -> Value {
    v.cloned().unwrap_or(Value::Null)
}

/// `CreateJob` from the dashboard's JSON (upstream `create_job` keyword arguments).
pub fn create_job_from(p: &Map<String, Value>) -> Result<CreateJob, RpcError> {
    let schedule = s(p, "schedule").ok_or_else(|| RpcError::refusal("invalid_params"))?;
    Ok(CreateJob {
        prompt: s(p, "prompt"),
        schedule,
        name: s(p, "name"),
        repeat: opt(p.get("repeat")),
        deliver: s(p, "deliver"),
        origin: p.get("origin").cloned(),
        skill: s(p, "skill"),
        skills: p.get("skills").cloned(),
        model: opt(p.get("model")),
        provider: opt(p.get("provider")),
        base_url: opt(p.get("base_url")),
        script: opt(p.get("script")),
        context_from: opt(p.get("context_from")),
        enabled_toolsets: opt(p.get("enabled_toolsets")),
        workdir: opt(p.get("workdir")),
        no_agent: p.get("no_agent").and_then(Value::as_bool).unwrap_or(false),
        attach_to_session: p.get("attach_to_session").and_then(Value::as_bool),
        monitor_script: opt(p.get("monitor_script")),
        monitor_url: opt(p.get("monitor_url")),
        reasoning_effort: opt(p.get("reasoning_effort")),
        failure_deliver: opt(p.get("failure_deliver")),
        catch_up: opt(p.get("catch_up")),
        paused: p.get("paused").and_then(Value::as_bool).unwrap_or(false),
        paused_reason: s(p, "paused_reason"),
        pinned: p.get("pinned").and_then(Value::as_bool).unwrap_or(false),
        interpreter: opt(p.get("interpreter")),
        timezone: opt(p.get("timezone")),
        grace_minutes: opt(p.get("grace_minutes")),
        wrap_response: opt(p.get("wrap_response")),
    })
}

/// `cron.create|update|pause|resume|rearm|trigger|remove` → the job (remove: `{ok: true}`;
/// rearm: `run_at` re-arms a one-shot, absent = now).
fn cron(a: &Authority, method: &str, p: &Map<String, Value>) -> Rpc {
    let store = CronStore::open(&a.home);
    if method == "cron.create" {
        let job = store.create_job(create_job_from(p)?).map_err(failed)?;
        return Ok(Value::Object(job));
    }
    let id = s(p, "id").ok_or_else(|| RpcError::refusal("invalid_params"))?;
    let job = |r: hermes_cron::Result<Option<hermes_cron::Job>>| r.map(|j| j.map(Value::Object));
    let found = match method {
        "cron.update" => {
            let updates = p
                .get("updates")
                .and_then(Value::as_object)
                .cloned()
                .ok_or_else(|| RpcError::refusal("invalid_params"))?;
            job(store.update_job(&id, updates))
        }
        "cron.pause" => job(store.pause_job(&id, s(p, "reason").as_deref(), false)),
        "cron.resume" => job(store.resume_job(&id)),
        "cron.rearm" => {
            let run_at = s(p, "run_at").unwrap_or_else(|| store.clock().now().to_rfc3339());
            job(store.rearm_oneshot(&id, &run_at))
        }
        "cron.trigger" => job(store.trigger_job(&id, s(p, "extra_prompt").as_deref())),
        _ => store
            .remove_job(&id, false)
            .map(|removed| removed.then(|| json!({"ok": true}))),
    };
    found
        .map_err(failed)?
        .ok_or_else(|| failed(format!("Job '{id}' not found")))
}

/// `cron.cancel` (`cronjob(action="cancel")`): stop the job's live run; the schedule is untouched.
/// Returns `{job, cancelled, execution_id, pid, detail}`.
fn cron_cancel(a: &Authority, p: &Map<String, Value>) -> Rpc {
    let store = CronStore::open(&a.home);
    let r = s(p, "id").ok_or_else(|| RpcError::refusal("invalid_params"))?;
    let job = store.resolve_job_ref(&r).map_err(failed)?.ok_or_else(|| {
        failed(format!(
            "Job with ID or name '{r}' not found. Use cronjob(action='list') to inspect jobs."
        ))
    })?;
    let id = job
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or(&r)
        .to_string();
    let pid = hermes_cron::ledger::cancellable_execution(&store, &id)
        .map_err(failed)?
        .and_then(|e| e.get("pid").cloned());
    let res = store
        .cancel_job_run(&id, s(p, "reason").as_deref())
        .map_err(failed)?;
    let mut out = json!({"job": job, "cancelled": res.cancelled, "detail": res.detail});
    if res.cancelled {
        out["execution_id"] = json!(res.execution_id);
        out["pid"] = pid.unwrap_or(Value::Null);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentFactory;
    use crate::authority::AuthorityOptions;
    use std::sync::Arc;

    fn authority(home: &std::path::Path) -> Arc<Authority> {
        let store =
            Arc::new(hermes_state::Store::open(home.join("state.db"), Default::default()).unwrap());
        let factory: AgentFactory = Arc::new(|_| Box::pin(async { Err("no agent".to_string()) }));
        Authority::new(AuthorityOptions {
            home: home.to_path_buf(),
            profile_id: "default".into(),
            instance_id: "i".into(),
            config: Arc::new(hermes_core::Config::default()),
            store: Some(store),
            factory,
        })
    }

    fn call(a: &Authority, m: &str, p: Value) -> Rpc {
        dispatch(a, m, p.as_object().unwrap(), Ok(())).unwrap()
    }

    #[tokio::test]
    async fn maintenance_needs_session_control() {
        let tmp = tempfile::tempdir().unwrap();
        let a = authority(tmp.path());
        let (adopter, _rx) =
            crate::authority::Viewer::scoped("uid:1", vec!["worker:adopt".into()], false);
        for (m, p) in [
            ("sessions.bulk_delete", json!({"ids": ["s1"]})),
            ("sessions.prune", json!({"older_than_days": 0})),
            (
                "cron.create",
                json!({"prompt": "x", "schedule": "every 1h"}),
            ),
        ] {
            let e = a
                .dispatch(&adopter, m, p.as_object().unwrap())
                .await
                .unwrap_err();
            assert_eq!(e.message, "permission_denied", "{m}");
        }
    }

    /// `test_canonical_wire_contract(s).py`: unknown, missing or mistyped keys are
    /// `4001 invalid_params` naming the field, before any handler runs.
    #[tokio::test]
    async fn declared_params_gate_canonical_verbs_before_their_handlers() {
        let tmp = tempfile::tempdir().unwrap();
        let a = authority(tmp.path());
        let (v, _rx) = crate::authority::Viewer::new("uid:1", vec!["session:read".into()]);
        for (method, params, field) in [
            (
                "prompt.receipt",
                json!({"session_id": "s", "admission_id": "a", "bogus": 1}),
                "bogus",
            ),
            ("prompt.cancel", json!({"session_id": "s"}), "admission_id"),
            (
                "session.mutate",
                json!({"session_id": "s", "request_id": "r1", "expected_revison": 0,
                "operation": "rename", "payload": {"title": "x"}}),
                "expected_revison",
            ),
            (
                "session.resume",
                json!({"session_id": "s", "execution_generaton": 100}),
                "execution_generaton",
            ),
            ("session.resume", json!({"session_id": ["s"]}), "session_id"),
        ] {
            let e = a
                .dispatch(&v, method, params.as_object().unwrap())
                .await
                .unwrap_err();
            assert_eq!(
                (e.code, e.data["reason"].as_str()),
                (4001, Some("invalid_params")),
                "{method}"
            );
            assert!(
                e.data["fields"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|f| f.as_str().unwrap().starts_with(field)),
                "{method}: {:?}",
                e.data
            );
        }
    }

    /// `test_session_delete_profile_isolation.py`: a delete routed to the wrong profile's
    /// store finds nothing; the owning profile's delete removes the row.
    #[test]
    fn delete_against_another_profile_leaves_the_session() {
        let tmp = tempfile::tempdir().unwrap();
        let winefox_home = tmp.path().join("profiles/winefox");
        std::fs::create_dir_all(&winefox_home).unwrap();
        let default = authority(tmp.path());
        let winefox = authority(&winefox_home);
        call(
            &winefox,
            "sessions.import",
            json!({"sessions": [{"id": "tg-winefox", "source": "telegram",
            "messages": [{"role": "user", "content": "hello from winefox"}]}]}),
        )
        .unwrap();
        let ids = json!({"ids": ["tg-winefox"]});
        assert_eq!(
            call(&default, "sessions.bulk_delete", ids.clone()).unwrap()["deleted"],
            0
        );
        assert!(
            store(&winefox)
                .unwrap()
                .get_session("tg-winefox")
                .unwrap()
                .is_some()
        );
        assert_eq!(
            call(&winefox, "sessions.bulk_delete", ids).unwrap()["deleted"],
            1
        );
        assert!(
            store(&winefox)
                .unwrap()
                .get_session("tg-winefox")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn import_then_delete_empty_prune_and_bulk_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let a = authority(tmp.path());
        let r = call(&a, "sessions.import", json!({"sessions": [
            {"id": "s1", "source": "cli", "title": "One", "messages": [{"role": "user", "content": "hi"}], "ended_at": 1.0},
            {"id": "s2", "source": "cli", "messages": [], "end_reason": "done"},
            {"id": "s3", "source": "cli"},
            {"source": "cli"}
        ]}))
        .unwrap();
        assert_eq!(r["imported"], 3);
        assert_eq!(r["errors"].as_array().unwrap().len(), 1);
        let again = call(&a, "sessions.import", json!({"sessions": [{"id": "s1"}]})).unwrap();
        assert_eq!(again["skipped_ids"], json!(["s1"]));
        // s2: ended + empty → removed; s3 is still open; s1 has a message.
        assert_eq!(
            call(&a, "sessions.delete_empty", json!({})).unwrap()["deleted"],
            1
        );
        let pr = call(&a, "sessions.prune", json!({"older_than_days": 0})).unwrap();
        assert_eq!(
            (pr["removed"].as_u64(), pr["skipped_open"].as_u64()),
            (Some(1), Some(1))
        );
        assert_eq!(
            call(&a, "sessions.bulk_delete", json!({"ids": ["s3"]})).unwrap()["deleted"],
            1
        );
        assert!(call(&a, "sessions.prune", json!({})).is_err());
    }

    #[test]
    fn cron_crud_goes_through_the_owner_store() {
        let tmp = tempfile::tempdir().unwrap();
        let a = authority(tmp.path());
        let job = call(
            &a,
            "cron.create",
            json!({"prompt": "report", "schedule": "every 1h", "name": "r"}),
        )
        .unwrap();
        let id = job["id"].as_str().unwrap().to_string();
        assert_eq!(
            call(&a, "cron.pause", json!({"id": id})).unwrap()["enabled"],
            false
        );
        assert_eq!(
            call(&a, "cron.resume", json!({"id": id})).unwrap()["enabled"],
            true
        );
        assert_eq!(
            call(
                &a,
                "cron.update",
                json!({"id": id, "updates": {"name": "renamed"}})
            )
            .unwrap()["name"],
            "renamed"
        );
        // Nothing in flight: the job is named back, nothing cancelled.
        let c = call(&a, "cron.cancel", json!({"id": "renamed"})).unwrap();
        assert_eq!(
            (c["job"]["id"].as_str(), &c["cancelled"]),
            (Some(id.as_str()), &json!(false))
        );
        // A recurring job cannot be re-armed as a one-shot.
        assert!(call(&a, "cron.rearm", json!({"id": id})).is_err());
        assert_eq!(
            call(&a, "cron.remove", json!({"id": id})).unwrap(),
            json!({"ok": true})
        );
        let e = call(&a, "cron.remove", json!({"id": id})).unwrap_err();
        assert_eq!(e.message, format!("Job '{id}' not found"));
    }
}
