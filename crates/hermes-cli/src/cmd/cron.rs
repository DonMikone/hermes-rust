//! `hermes-rs cron …` (upstream `hermes_cli/cron.py`, `subcommands/cron.py`). Reads come from the
//! store; job mutations go through the owner (`cron.*` verbs) so only the owner writes `cron/`.

use crate::cli::{CronArgs, CronCmd, CronJobFields};
use hermes_cron::{CronStore, Job, jobs};
use serde_json::{Map, Value, json};
use std::path::Path;

fn profile(home: &Path) -> String {
    hermes_gateway::service::profile_name_from_home(
        home,
        &hermes_core::home::Resolver::process().default_root(),
    )
    .unwrap_or_else(|| "default".into())
}

fn banner(title: &str) -> String {
    let rule = "─".repeat(73);
    format!("\n┌{rule}┐\n│{}{:<48}│\n└{rule}┘\n", " ".repeat(25), title)
}

fn s(job: &Job, k: &str) -> String {
    jobs::text(job, k)
}

fn job_rows(job: &Job) -> Vec<(&'static str, String)> {
    let repeat = job.get("repeat").cloned().unwrap_or(Value::Null);
    let deliver = match job.get("deliver") {
        Some(Value::String(d)) => d.clone(),
        Some(Value::Array(a)) if !a.is_empty() => a
            .iter()
            .map(hermes_core::pyjson::py_str)
            .collect::<Vec<_>>()
            .join(", "),
        _ => "local".into(),
    };
    let skills = jobs::normalize_skill_list(job.get("skill"), job.get("skills"));
    let monitor = [s(job, "monitor_script"), s(job, "monitor_url")]
        .into_iter()
        .find(|v| !v.is_empty());
    let mut rows = vec![
        (
            "Name",
            job.get("name")
                .map(hermes_core::pyjson::py_str)
                .unwrap_or_else(|| "(unnamed)".into()),
        ),
        (
            "Schedule",
            Some(s(job, "schedule_display"))
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| {
                    job.get("schedule")
                        .and_then(|v| v.get("value"))
                        .map(hermes_core::pyjson::py_str)
                        .unwrap_or_else(|| "?".into())
                }),
        ),
        (
            "Repeat",
            match repeat.get("times").and_then(Value::as_i64) {
                Some(t) if t > 0 => format!(
                    "{}/{t}",
                    repeat.get("completed").and_then(Value::as_i64).unwrap_or(0)
                ),
                _ => "∞".into(),
            },
        ),
        (
            "Next run",
            Some(s(job, "next_run_at"))
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| "—".into()),
        ),
        ("Deliver", deliver),
    ];
    let optional = [
        ("Skills", skills.join(", ")),
        ("Script", s(job, "script")),
        (
            "Monitor",
            monitor
                .map(|m| format!("{m} (agent runs only on output change)"))
                .unwrap_or_default(),
        ),
        (
            "Mode",
            if job.get("no_agent").is_some_and(hermes_core::config::truthy) {
                "no-agent (script stdout delivered directly)".into()
            } else {
                String::new()
            },
        ),
        ("Timezone", s(job, "timezone")),
        (
            "Grace",
            job.get("grace_minutes")
                .filter(|v| !v.is_null())
                .map(|g| format!("{g} min"))
                .unwrap_or_default(),
        ),
        ("Workdir", s(job, "workdir")),
        ("Python", s(job, "interpreter")),
        (
            "Last run",
            if s(job, "last_status").is_empty() {
                String::new()
            } else {
                let st = s(job, "last_status");
                let disp = if st == "ok" {
                    st
                } else {
                    format!("{st}: {}", s(job, "last_error"))
                };
                format!(
                    "{}  {disp}",
                    Some(s(job, "last_run_at"))
                        .filter(|v| !v.is_empty())
                        .unwrap_or_else(|| "?".into())
                )
            },
        ),
    ];
    rows.extend(optional.into_iter().filter(|(_, v)| !v.is_empty()));
    rows
}

/// `cron_list` text.
pub(crate) fn list_text(home: &Path, show_all: bool) -> String {
    let store = CronStore::open(home);
    let mut all = match store.list_jobs(true) {
        Ok(j) => j,
        Err(e) => return format!("Error: {e}"),
    };
    if !show_all {
        all.retain(|j| {
            j.get("enabled").is_some_and(hermes_core::config::truthy)
                || j.get("enabled").is_none()
                || jobs::effective_job_state(j) == "paused"
        });
    }
    if all.is_empty() {
        return format!(
            "No scheduled jobs in profile '{}'.\nCreate one with 'hermes-rs cron create ...' or the /cron command in chat.",
            profile(home)
        );
    }
    let mut out = banner(&format!("Scheduled Jobs (profile: {})", profile(home)));
    for job in &all {
        let state = jobs::effective_job_state(job);
        let badge = match state.as_str() {
            "paused" => "[paused]",
            "completed" => "[completed]",
            _ if job.get("enabled").is_none_or(hermes_core::config::truthy) => "[active]",
            _ => "[disabled]",
        };
        out.push_str(&format!("  {} {badge}\n", s(job, "id")));
        for (label, value) in job_rows(job) {
            out.push_str(&format!("    {:<11}{value}\n", format!("{label}:")));
        }
        if !s(job, "last_delivery_error").is_empty() {
            out.push_str(&format!(
                "    ⚠ The result was not delivered: {}\n",
                s(job, "last_delivery_error")
            ));
        }
        out.push('\n');
    }
    if hermes_gateway::status::get_running_pid(home).is_none() {
        out.push_str("⚠ The gateway is not running — jobs won't fire. Start it with 'hermes-rs gateway run' or 'hermes-rs gateway install'.\n");
    }
    out
}

/// Job fields → owner `cron.create` / `cron.update` JSON.
pub(crate) fn fields_json(f: &CronJobFields, out: &mut Map<String, Value>) {
    let mut put = |k: &str, v: Option<&String>| {
        if let Some(v) = v {
            out.insert(k.into(), json!(v));
        }
    };
    put("name", f.name.as_ref());
    put("deliver", f.deliver.as_ref());
    put("failure_deliver", f.failure_deliver.as_ref());
    put("script", f.script.as_ref());
    put("monitor_script", f.monitor_script.as_ref());
    put("monitor_url", f.monitor_url.as_ref());
    put("workdir", f.workdir.as_ref());
    put("model", f.model.as_ref());
    put("provider", f.provider.as_ref());
    put("reasoning_effort", f.reasoning_effort.as_ref());
    put("interpreter", f.interpreter.as_ref());
    put("timezone", f.timezone.as_ref());
    if let Some(r) = &f.repeat {
        out.insert(
            "repeat".into(),
            r.parse::<i64>()
                .map(Value::from)
                .unwrap_or_else(|_| json!(r)),
        );
    }
    if let Some(g) = &f.grace_minutes {
        out.insert(
            "grace_minutes".into(),
            g.parse::<i64>().map(Value::from).unwrap_or(Value::Null),
        );
    }
    if let Some(c) = &f.catch_up {
        out.insert("catch_up".into(), json!(c == "on"));
    }
    if f.wrap_response {
        out.insert("wrap_response".into(), json!(true));
    } else if f.no_wrap_response {
        out.insert("wrap_response".into(), json!(false));
    }
    if !f.skill.is_empty() {
        out.insert("skills".into(), json!(f.skill));
    }
    if f.pin {
        out.insert("pinned".into(), json!(true));
    }
    if f.continuity {
        out.insert("context_from".into(), json!(["self"]));
    }
}

async fn owner_call(home: &Path, method: &str, params: Value) -> Result<Value, String> {
    let client = crate::chat::connect(home)
        .await
        .map_err(|e| e.to_string())?;
    client.rpc(method, params).await.map_err(|e| e.to_string())
}

/// One owner call from the sync CLI (refused with exit 3 under a Python owner).
fn owner_value(home: &Path, method: &str, params: Value) -> Result<Result<Value, String>, i32> {
    crate::python_owner_guard(home)?;
    Ok(crate::block_on_value(owner_call(home, method, params)))
}

/// `job.get('name', fallback)`.
fn job_label(job: &Value, fallback: &str) -> String {
    job.get("name")
        .map(hermes_core::pyjson::py_str)
        .unwrap_or_else(|| fallback.to_string())
}

fn print_job_saved(verb: &str, job: &Value) {
    let id = job.get("id").and_then(Value::as_str).unwrap_or("?");
    let name = job.get("name").and_then(Value::as_str).unwrap_or("");
    println!(
        "✓ {verb} job {id}{}",
        if name.is_empty() {
            String::new()
        } else {
            format!(" ({name})")
        }
    );
    if let Some(next) = job.get("next_run_at").and_then(Value::as_str) {
        println!("  Next run: {next}");
    }
}

fn owner_mutation(home: &Path, method: &str, params: Value, verb: &str) -> i32 {
    if let Err(code) = crate::python_owner_guard(home) {
        return code;
    }
    let home = home.to_path_buf();
    let verb = verb.to_string();
    let method = method.to_string();
    crate::block_on(async move {
        match owner_call(&home, &method, params).await {
            Ok(job) => {
                if method == "cron.remove" {
                    println!("✓ Removed job");
                } else {
                    print_job_saved(&verb, &job);
                }
                0
            }
            Err(e) => {
                eprintln!("Error: {e}");
                1
            }
        }
    })
}

/// Entry.
pub(crate) fn run(home: &Path, a: CronArgs) -> i32 {
    if a.accept_hooks {
        // SAFETY: single-threaded startup.
        unsafe { std::env::set_var("HERMES_ACCEPT_HOOKS", "1") };
    }
    let store = CronStore::open(home);
    match a.command.unwrap_or(CronCmd::List { all: false }) {
        CronCmd::List { all } => {
            print!("{}", list_text(home, all));
            0
        }
        CronCmd::Create {
            schedule,
            prompt,
            fields,
            no_agent,
            paused,
            paused_reason,
        } => {
            if paused_reason.is_some() && !paused {
                eprintln!("Error: --paused-reason requires --paused");
                return 2;
            }
            let mut p = Map::new();
            p.insert("schedule".into(), json!(schedule));
            if let Some(pr) = prompt {
                p.insert("prompt".into(), json!(pr));
            }
            fields_json(&fields, &mut p);
            p.insert("no_agent".into(), json!(no_agent));
            p.insert("paused".into(), json!(paused));
            if let Some(r) = paused_reason {
                p.insert("paused_reason".into(), json!(r));
            }
            owner_mutation(home, "cron.create", Value::Object(p), "Created")
        }
        CronCmd::Edit {
            job_id,
            schedule,
            prompt,
            fields,
            inherit_wrap_response,
            add_skill,
            remove_skill,
            clear_skills,
            no_agent,
            agent,
            no_continuity,
            unpin,
        } => {
            let mut u = Map::new();
            if let Some(sc) = schedule {
                u.insert("schedule".into(), json!(sc));
            }
            if let Some(pr) = prompt {
                u.insert("prompt".into(), json!(pr));
            }
            fields_json(&fields, &mut u);
            if inherit_wrap_response {
                u.insert("wrap_response".into(), Value::Null);
            }
            if clear_skills || !add_skill.is_empty() || !remove_skill.is_empty() {
                let current = store
                    .resolve_job_ref(&job_id)
                    .ok()
                    .flatten()
                    .map(|j| jobs::normalize_skill_list(j.get("skill"), j.get("skills")))
                    .unwrap_or_default();
                let mut skills: Vec<String> = if clear_skills {
                    Vec::new()
                } else if fields.skill.is_empty() {
                    current
                } else {
                    fields.skill.clone()
                };
                skills.extend(add_skill);
                skills.retain(|s| !remove_skill.contains(s));
                u.insert("skills".into(), json!(skills));
            }
            if no_agent {
                u.insert("no_agent".into(), json!(true));
            } else if agent {
                u.insert("no_agent".into(), json!(false));
            }
            if no_continuity {
                u.insert("context_from".into(), Value::Null);
            }
            if unpin {
                u.insert("pinned".into(), json!(false));
            }
            owner_mutation(
                home,
                "cron.update",
                json!({"id": job_id, "updates": u}),
                "Updated",
            )
        }
        CronCmd::Pause { job_id } => {
            owner_mutation(home, "cron.pause", json!({"id": job_id}), "Paused")
        }
        CronCmd::Resume {
            job_id,
            at,
            run_now,
        } => {
            // `cron_resume`: plain resume, or re-arm a one-shot (`--at`, `--run-now` = now).
            if at.is_some() && run_now {
                println!("Use exactly one of --at or --run-now.");
                return 1;
            }
            if at.is_none() && !run_now {
                return owner_mutation(home, "cron.resume", json!({"id": job_id}), "Resumed");
            }
            match store.resolve_job_ref(&job_id) {
                Ok(Some(_)) => {}
                Ok(None) => {
                    println!("Job not found: {job_id}");
                    return 1;
                }
                Err(e) => {
                    println!("Failed to re-arm job: {e}");
                    return 1;
                }
            }
            let mut p = json!({"id": job_id});
            if let Some(at) = at {
                p["run_at"] = json!(at);
            }
            match owner_value(home, "cron.rearm", p) {
                Err(code) => code,
                Ok(Err(e)) => {
                    println!("Failed to re-arm job: {e}");
                    1
                }
                Ok(Ok(job)) => {
                    println!(
                        "Re-armed job: {} ({job_id})\n  Next run: {}",
                        job_label(&job, &job_id),
                        job.get("next_run_at")
                            .map(hermes_core::pyjson::py_str)
                            .unwrap_or_else(|| "None".into())
                    );
                    0
                }
            }
        }
        CronCmd::Run { job_id } => {
            owner_mutation(home, "cron.trigger", json!({"id": job_id}), "Triggered")
        }
        CronCmd::Remove { job_id } => {
            owner_mutation(home, "cron.remove", json!({"id": job_id}), "Removed")
        }
        CronCmd::Cancel { job_id, reason } => {
            // `cron_cancel`: stop the live run; the schedule is untouched.
            let p = json!({"id": job_id, "reason": reason});
            let r = match owner_value(home, "cron.cancel", p) {
                Err(code) => return code,
                Ok(Err(e)) => {
                    println!("Failed to cancel run: {e}");
                    return 1;
                }
                Ok(Ok(r)) => r,
            };
            let label = format!("{} ({job_id})", job_label(&r["job"], &job_id));
            if r["cancelled"] != true {
                println!("Nothing to cancel for {label}");
                return 0;
            }
            let py = |k: &str| hermes_core::pyjson::py_str(&r[k]);
            println!("Cancel requested for {label}");
            println!("  Execution: {} (pid {})", py("execution_id"), py("pid"));
            println!("  {}", r["detail"].as_str().unwrap_or(""));
            0
        }
        CronCmd::Status => {
            match hermes_gateway::status::get_running_pid(home) {
                Some(pid) => {
                    println!("✓ Gateway is running (PID {pid}) — cron jobs fire from its ticker.")
                }
                None => println!(
                    "✗ Gateway is not running — cron jobs will not fire.\n  Start it with: hermes-rs gateway run"
                ),
            }
            if let Some(age) = store.ticker_heartbeat_age() {
                println!("  Last ticker heartbeat: {age:.0}s ago");
            }
            if let Some(err) = store.ticker_last_error() {
                println!("  Last ticker error: {err}");
            }
            let n = store.list_jobs(false).map(|j| j.len()).unwrap_or(0);
            println!("  {n} active job(s)");
            0
        }
        CronCmd::Runs { job_id, limit } => {
            let job = job_id
                .as_deref()
                .and_then(|r| store.resolve_job_ref(r).ok().flatten());
            let id = job.as_ref().map(|j| s(j, "id")).or(job_id);
            match hermes_cron::ledger::list_executions(&store, id.as_deref(), limit as i64, None) {
                Ok(rows) if rows.is_empty() => {
                    println!("No runs recorded.");
                    0
                }
                Ok(rows) => {
                    for r in rows {
                        let g = |k: &str| {
                            r.get(k)
                                .map(hermes_core::pyjson::py_str)
                                .unwrap_or_default()
                        };
                        println!(
                            "  {}  {}  {}  {}",
                            g("claimed_at"),
                            g("job_id"),
                            g("status"),
                            g("id")
                        );
                    }
                    0
                }
                Err(e) => {
                    eprintln!("Error: {e}");
                    1
                }
            }
        }
        CronCmd::Notepad {
            job_id,
            notepad_action,
            key,
            value,
        } => notepad(
            &store,
            &job_id,
            notepad_action.as_deref().unwrap_or("list"),
            key,
            value,
        ),
        CronCmd::Doctor => {
            let mut issues = 0;
            if hermes_gateway::status::get_running_pid(home).is_none() {
                println!("⚠ Gateway is not running: jobs will not fire.");
                issues += 1;
            }
            match store.load_jobs() {
                Ok(j) => println!("✓ jobs.json readable ({} job(s))", j.len()),
                Err(e) => {
                    println!("✗ jobs.json: {e}");
                    issues += 1;
                }
            }
            i32::from(issues > 0)
        }
        CronCmd::Tick { .. } => {
            // ponytail: headless ticks run no agent jobs (upstream refuses them without a gateway too);
            // the owner's ticker is the only executor in hermes-rs.
            match hermes_gateway::status::get_running_pid(home) {
                Some(pid) => println!(
                    "The gateway (PID {pid}) owns this profile's cron ticker; nothing to do."
                ),
                None => println!(
                    "No gateway serves this profile; agent jobs only run inside the gateway. Start it with 'hermes-rs gateway run'."
                ),
            }
            0
        }
    }
}

fn notepad(
    store: &CronStore,
    job_id: &str,
    action: &str,
    key: Option<String>,
    value: Option<String>,
) -> i32 {
    use hermes_cron::notepad as np;
    if matches!(action, "get" | "set" | "delete") && key.is_none() {
        eprintln!("Error: a notepad key is required");
        return 2;
    }
    let k = key.unwrap_or_default();
    let r: Result<(), String> = match action {
        "list" => np::list_notes(store, job_id)
            .map_err(|e| e.to_string())
            .map(|notes| {
                if notes.is_empty() {
                    println!("Notepad is empty.");
                }
                for n in notes {
                    let g = |k: &str| {
                        n.get(k)
                            .map(hermes_core::pyjson::py_str)
                            .unwrap_or_default()
                    };
                    println!("  {} = {}", g("key"), g("value"));
                }
            }),
        "get" => np::get_note(store, job_id, &k)
            .map_err(|e| e.to_string())
            .map(|v| println!("{}", v.unwrap_or_default())),
        "set" => np::set_note(store, job_id, &k, value.as_deref().unwrap_or(""))
            .map_err(|e| e.to_string())
            .map(|_| println!("✓ Saved {k}")),
        "delete" => np::delete_note(store, job_id, &k)
            .map_err(|e| e.to_string())
            .map(|d| {
                if d {
                    println!("✓ Deleted {k}")
                } else {
                    println!("No note {k}")
                }
            }),
        _ => Err(format!("unknown notepad action {action}")),
    };
    match r {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("Error: {e}");
            1
        }
    }
}
