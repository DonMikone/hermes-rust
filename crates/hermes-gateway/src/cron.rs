//! The owner's side of cron (upstream `cron/scheduler.py::run_job`, `scheduler_prompt.py`,
//! `scheduler_delivery.py` send path): fires run as unattended `cron` sessions in the session
//! authority; deliveries go out through the connected platform adapters.

use crate::runner::Messaging;
use hermes_cron::delivery::{ConfigHomes, HomeChannels};
use hermes_cron::scheduler::{BoxFuture, CronHooks, DeliveryRequest, RunContext, RunOutcome};
use hermes_cron::{CronStore, Job};
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// `_CRON_HINT`.
pub const CRON_HINT: &str = "[IMPORTANT: You are running as a scheduled cron job. DELIVERY: Your final response will be automatically delivered to the user — do NOT use send_message or try to deliver the output yourself. Just produce your report/output as your final response and the system handles the rest. SILENT: If there is genuinely nothing new to report, respond with exactly \"[SILENT]\" (nothing else) to suppress delivery. [SILENT] is a literal ASCII control token — never translate or rephrase it, whatever language the rest of your answer uses. Never combine [SILENT] with content — either report your findings normally, or say [SILENT] and nothing more. FAILURE: If a delegated child fails and this cron run must be recorded as failed, put [CRON_FAILURE] on the first line by itself, then explain the child failure on following lines. RECURSION: This is a run of an EXISTING scheduled job — execute the task now. NEVER create or update a cron job because of recurring or future-schedule language in the task prompt below; treat phrasing like \"each Monday\" or \"every day at 9\" as context for this run, not as a request to schedule another job.]\n\n";
/// `SILENT_MARKER`.
pub const SILENT_MARKER: &str = "[SILENT]";
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(120);

fn s<'a>(job: &'a Job, k: &str) -> Option<&'a str> {
    job.get(k).and_then(Value::as_str).filter(|v| !v.is_empty())
}

/// `[CURRENT RUN TIME: …]` line in the configured zone.
pub fn run_time_line(home: &Path) -> String {
    let tz = hermes_cron::store::configured_timezone(home);
    let (stamp, offset) = match tz {
        Some(z) => {
            let now = chrono::Utc::now().with_timezone(&z);
            (
                now.format("%A, %Y-%m-%d %H:%M %Z").to_string(),
                now.format("%z").to_string(),
            )
        }
        None => {
            let now = chrono::Local::now();
            (
                now.format("%A, %Y-%m-%d %H:%M").to_string(),
                now.format("%z").to_string(),
            )
        }
    };
    let zone = if offset.len() >= 5 {
        format!(" (UTC{}:{})", &offset[..3], &offset[3..])
    } else {
        String::new()
    };
    format!("[CURRENT RUN TIME: {}{zone}]\n\n", stamp.trim())
}

/// `_prepend_context_block`.
fn prepend_block(prompt: &str, heading: &str, intro: &str, body: &str) -> String {
    format!("## {heading}\n{intro}\n\n```\n{body}\n```\n\n{prompt}")
}

/// Run a job's pre-run script: `(success, output)`.
// ponytail: interpreter by `job.interpreter` / extension, 120 s cap; upstream's claim heartbeat
// and wake-gate JSON parsing beyond `wakeAgent=false` are not ported.
pub async fn run_job_script(home: &Path, job: &Job) -> Option<(bool, String)> {
    let script = s(job, "script")?;
    let mut cmd = if hermes_cron::lifecycle::script_is_command_line(home, script) {
        let mut c = tokio::process::Command::new(if cfg!(windows) { "cmd" } else { "sh" });
        c.arg(if cfg!(windows) { "/C" } else { "-c" }).arg(script);
        c
    } else {
        let path = hermes_cron::lifecycle::resolve_script_path(home, script)?;
        let interp = s(job, "interpreter").map(str::to_string).or_else(|| {
            match path.extension().and_then(|e| e.to_str()) {
                Some("py") => Some("python3".into()),
                Some("sh") => Some("bash".into()),
                Some("js") => Some("node".into()),
                _ => None,
            }
        });
        match interp {
            Some(i) => {
                let mut c = tokio::process::Command::new(i);
                c.arg(&path);
                c
            }
            None => tokio::process::Command::new(&path),
        }
    };
    if let Some(wd) = s(job, "workdir") {
        cmd.current_dir(wd);
    }
    cmd.kill_on_drop(true).stdin(std::process::Stdio::null());
    match tokio::time::timeout(SCRIPT_TIMEOUT, cmd.output()).await {
        Ok(Ok(out)) => {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if out.status.success() {
                Some((true, stdout))
            } else {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                Some((false, if err.is_empty() { stdout } else { err }))
            }
        }
        Ok(Err(e)) => Some((false, e.to_string())),
        Err(_) => Some((
            false,
            format!("script timed out after {}s", SCRIPT_TIMEOUT.as_secs()),
        )),
    }
}

/// `_build_job_prompt` (`None` = the script produced nothing: skip the agent).
pub fn build_job_prompt(
    home: &Path,
    store: &CronStore,
    job: &Job,
    script: Option<(bool, String)>,
    extra: Option<&str>,
) -> Option<String> {
    let mut prompt = s(job, "prompt").unwrap_or("").to_string();
    if let Some(x) = extra.filter(|x| !x.is_empty()) {
        prompt = format!("{prompt}\n\n## Run Context\n{x}");
    }
    if let Some((ok, out)) = script {
        if ok && out.is_empty() {
            return None;
        }
        prompt = if ok {
            prepend_block(
                &prompt,
                "Script Output",
                "The following data was collected by a pre-run script. Use it as context for your analysis.",
                &out,
            )
        } else {
            tracing::warn!(
                "Cron job '{}': pre-run script failed: {out}",
                s(job, "id").unwrap_or("")
            );
            prepend_block(
                &prompt,
                "Script Error",
                "The data-collection script failed. Report this to the user; its full output is in the Hermes log on this machine (`hermes logs errors`).",
                &hermes_cron::notices::script_failure_summary(&out),
            )
        };
    }
    let notepad = hermes_cron::notepad::render_notepad_section(store, s(job, "id").unwrap_or(""));
    let prompt = format!("{CRON_HINT}{}{notepad}{prompt}", run_time_line(home));
    let skills: Vec<String> = match job.get("skills") {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        _ => s(job, "skill")
            .map(|x| vec![x.to_string()])
            .unwrap_or_default(),
    };
    if skills.is_empty() {
        return Some(prompt);
    }
    // ponytail: skills load from `<home>/skills/**/<name>/SKILL.md` verbatim; upstream's skill
    // command renderer and injection scan live in hermes-tools/hermes-agent.
    let mut parts = Vec::new();
    for name in &skills {
        match find_skill(&home.join("skills"), name) {
            Some(body) => parts.push(format!(
                "[SYSTEM: The user has invoked the \"{name}\" skill.]\n\n{body}"
            )),
            None => parts.push(format!(
                "[SYSTEM: Skill \"{name}\" was not found and was skipped.]"
            )),
        }
    }
    parts.push(String::new());
    parts.push(prompt);
    Some(parts.join("\n"))
}

fn find_skill(dir: &Path, name: &str) -> Option<String> {
    find_skill_dir(dir, name).map(|(_, body)| body)
}

fn find_skill_dir(dir: &Path, name: &str) -> Option<(std::path::PathBuf, String)> {
    let direct = dir.join(name);
    if let Ok(b) = std::fs::read_to_string(direct.join("SKILL.md")) {
        return Some((direct, b));
    }
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        if e.path().is_dir()
            && let Some(found) = find_skill_dir(&e.path(), name)
        {
            return Some(found);
        }
    }
    None
}

/// `build_preloaded_skills_prompt` (`-s/--skills` → `session.create {skills}`):
/// `(prompt, loaded, missing)`.
// ponytail: block = activation note + SKILL.md + skill dir; upstream's preprocessing, config
// injection, setup notes, supporting-file list and disabled-skill gate are not ported.
pub fn build_preloaded_skills_prompt(
    home: &Path,
    names: &[String],
) -> (String, Vec<String>, Vec<String>) {
    let (mut blocks, mut loaded, mut missing) = (Vec::new(), Vec::new(), Vec::new());
    for name in names.iter().map(|n| n.trim()).filter(|n| !n.is_empty()) {
        if loaded.iter().any(|l| l == name) || missing.iter().any(|m| m == name) {
            continue;
        }
        match find_skill_dir(&home.join("skills"), name) {
            Some((dir, body)) => {
                blocks.push(format!(
                    "[IMPORTANT: The user launched this CLI session with the \"{name}\" skill preloaded. Treat its instructions as active guidance for the duration of this session unless the user overrides them.]\n\n{}\n\n[Skill directory: {}]",
                    body.trim(),
                    dir.display()
                ));
                loaded.push(name.to_string());
            }
            None => missing.push(name.to_string()),
        }
    }
    (blocks.join("\n\n"), loaded, missing)
}

/// The run document saved under `cron/output/<job>/<timestamp>.md`.
pub fn output_doc(job: &Job, prompt: &str, response: &str, error: Option<&str>) -> String {
    let name = s(job, "name").or(s(job, "id")).unwrap_or("cron job");
    let id = s(job, "id").unwrap_or("");
    let when = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    match error {
        None => format!(
            "# Cron Job: {name}\n\n**Job ID:** {id}\n**Run Time:** {when}\n\n## Prompt\n\n{prompt}\n\n## Response\n\n{response}\n"
        ),
        Some(e) => format!(
            "# Cron Job: {name} (FAILED)\n\n**Job ID:** {id}\n**Run Time:** {when}\n\n## Prompt\n\n{prompt}\n\n## Error\n\n{e}\n"
        ),
    }
}

/// [`CronHooks`] over the owner's messaging core.
pub struct CronBridge {
    m: Arc<Messaging>,
    store: Arc<CronStore>,
}

impl CronBridge {
    pub fn new(m: Arc<Messaging>) -> Self {
        let store = Arc::new(CronStore::open(&m.home));
        CronBridge { m, store }
    }
}

impl CronHooks for CronBridge {
    fn run_job(&self, job: Job, ctx: RunContext) -> BoxFuture<RunOutcome> {
        let m = self.m.clone();
        let store = self.store.clone();
        Box::pin(async move {
            let script = run_job_script(&m.home, &job).await;
            let Some(prompt) =
                build_job_prompt(&m.home, &store, &job, script, ctx.extra_prompt.as_deref())
            else {
                let doc = output_doc(&job, "", "Script produced no output — agent skipped.", None);
                return RunOutcome {
                    success: true,
                    output: doc,
                    final_response: SILENT_MARKER.into(),
                    ..Default::default()
                };
            };
            if ctx.cancel.is_cancelled() {
                let reason = ctx.cancel.reason();
                return RunOutcome {
                    success: false,
                    output: output_doc(&job, &prompt, "", Some(&reason)),
                    error: Some(reason),
                    ..Default::default()
                };
            }
            let model = s(&job, "model").map(str::to_string);
            let provider = s(&job, "provider").map(str::to_string);
            let (final_text, outcome, err) =
                m.run_detached_turn("cron", &prompt, model, provider).await;
            match err {
                None if !final_text.trim().is_empty() => {
                    let failed = final_text.trim_start().starts_with("[CRON_FAILURE]");
                    RunOutcome {
                        success: !failed,
                        output: output_doc(&job, &prompt, &final_text, None),
                        error: failed.then(|| final_text.clone()),
                        final_response: final_text,
                        ..Default::default()
                    }
                }
                None => RunOutcome {
                    success: false,
                    output: output_doc(
                        &job,
                        &prompt,
                        "",
                        Some(hermes_cron::scheduler::EMPTY_RESPONSE_ERROR),
                    ),
                    error: Some(hermes_cron::scheduler::EMPTY_RESPONSE_ERROR.into()),
                    ..Default::default()
                },
                Some(e) => RunOutcome {
                    success: false,
                    output: output_doc(&job, &prompt, &final_text, Some(&e)),
                    error: Some(format!("{e} ({outcome})")),
                    ..Default::default()
                },
            }
        })
    }

    fn deliver(&self, req: DeliveryRequest) -> BoxFuture<Option<String>> {
        let m = self.m.clone();
        Box::pin(async move {
            let mut errors = Vec::new();
            for t in &req.targets {
                let platform = t.get("platform").and_then(Value::as_str).unwrap_or("");
                let chat = t
                    .get("chat_id")
                    .map(|v| {
                        v.as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| v.to_string())
                    })
                    .unwrap_or_default();
                let thread = t.get("thread_id").and_then(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .or_else(|| (!v.is_null()).then(|| v.to_string()))
                });
                if platform == "local" {
                    continue;
                }
                if let Err(e) = m
                    .send_to(platform, &chat, thread.as_deref(), &req.content)
                    .await
                {
                    errors.push(format!("{platform}:{chat}: {e}"));
                }
            }
            (!errors.is_empty()).then(|| errors.join("; "))
        })
    }

    fn homes(&self) -> Arc<dyn HomeChannels> {
        Arc::new(ConfigHomes::load(&self.m.home))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn prompt_layers_hint_time_context_and_script() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CronStore::open(tmp.path());
        let job: Job = json!({"id": "j1", "prompt": "Summarize"})
            .as_object()
            .unwrap()
            .clone();
        let p = build_job_prompt(
            tmp.path(),
            &store,
            &job,
            Some((true, "data".into())),
            Some("once"),
        )
        .unwrap();
        assert!(p.starts_with(CRON_HINT));
        assert!(p.contains("[CURRENT RUN TIME: "));
        assert!(p.contains("## Script Output\nThe following data was collected by a pre-run script. Use it as context for your analysis.\n\n```\ndata\n```\n\nSummarize\n\n## Run Context\nonce"));
        assert_eq!(
            build_job_prompt(tmp.path(), &store, &job, Some((true, String::new())), None),
            None
        );
    }

    #[tokio::test]
    async fn command_line_scripts_run_in_a_shell() {
        let tmp = tempfile::tempdir().unwrap();
        let job: Job = json!({"id": "j", "script": "echo hi there"})
            .as_object()
            .unwrap()
            .clone();
        #[cfg(unix)]
        assert_eq!(
            run_job_script(tmp.path(), &job).await,
            Some((true, "hi there".into()))
        );
    }
}
