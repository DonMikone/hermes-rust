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

const MAX_CONTEXT_CHARS: usize = 8000;
const SELF_CONTEXT_INTRO: &str = "The following is this job's most recent non-silent output from a previous run. Use it for continuity: avoid repeating what was already reported, and continue where the last run left off.";
const UPSTREAM_CONTEXT_INTRO: &str = "The following is the most recent output from a preceding cron job. Use it as context for your analysis.";
const PROMPT_HEADING: &str = "## Prompt\n\n";

/// `^<label>(\d+)\n<heading>` at `at` (multiline anchor): `(count, end)`.
fn frame_at(doc: &str, at: usize, label: &str, heading: &str) -> Option<(usize, usize)> {
    let rest = doc.get(at..)?.strip_prefix(label)?;
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    let n = rest[..digits].parse().ok()?;
    let tail = rest[digits..].strip_prefix('\n')?.strip_prefix(heading)?;
    Some((n, doc.len() - tail.len()))
}

/// `_archive_answer`: the reusable answer of a stored run (length frame when present, else the
/// text after the last `## Response`); `None` = blank, silent or truncated.
fn archive_answer(archive: &str) -> Option<String> {
    const PROMPT_FRAME: &str = "**Prompt Characters:** ";
    let prompt_frame = archive
        .match_indices(PROMPT_FRAME)
        .filter(|(i, _)| *i == 0 || archive.as_bytes()[i - 1] == b'\n')
        .find_map(|(i, _)| frame_at(archive, i, PROMPT_FRAME, PROMPT_HEADING));
    let answer = match prompt_frame {
        Some((n, end)) if archive.find(PROMPT_HEADING) == Some(end - PROMPT_HEADING.len()) => {
            let start = archive[end..]
                .char_indices()
                .nth(n)
                .map_or(archive.len(), |(i, _)| end + i)
                + 2;
            let (len, body) = archive.get(start..).and_then(|_| {
                frame_at(
                    archive,
                    start,
                    "**Response Characters:** ",
                    "## Response\n\n",
                )
            })?;
            let tail = &archive[body..];
            if tail.chars().count() != len + 1 || !tail.ends_with('\n') {
                return None;
            }
            tail[..tail.len() - 1].trim().to_string()
        }
        _ => match archive.rfind("## Response") {
            None => return Some(archive.trim().to_string()),
            Some(i) => archive[i + "## Response".len()..].trim().to_string(),
        },
    };
    (!answer.is_empty() && !hermes_cron::notices::is_silence_response(&answer)).then_some(answer)
}

/// `_clip_to_context_budget`: oversized context keeps head and tail.
fn clip_to_context_budget(text: &str) -> String {
    let n = text.chars().count();
    if n <= MAX_CONTEXT_CHARS {
        return text.to_string();
    }
    let keep = MAX_CONTEXT_CHARS / 2;
    let head: String = text.chars().take(keep).collect();
    let tail: String = text.chars().skip(n - keep).collect();
    format!(
        "{head}\n\n[... {} chars omitted ...]\n\n{tail}",
        n - 2 * keep
    )
}

/// `_inject_context_from`: prepend the latest usable output of each `context_from` job.
fn inject_context_from(store: &CronStore, job: &Job, mut prompt: String) -> String {
    let refs: Vec<String> = match job.get("context_from") {
        Some(Value::String(x)) if !x.is_empty() => vec![x.clone()],
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string))
            .collect(),
        _ => return prompt,
    };
    let own = s(job, "id").unwrap_or("");
    for r in refs {
        let source = if r.trim().eq_ignore_ascii_case("self") {
            own.to_string()
        } else {
            r
        };
        let is_self = source == own;
        if source.is_empty()
            || !source
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            tracing::warn!("context_from: skipping invalid job_id {source:?} for job_id={own:?}");
            continue;
        }
        let Ok(dir) = store.job_output_dir(&source) else {
            continue;
        };
        let mut files: Vec<(std::time::SystemTime, std::path::PathBuf)> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "md"))
            .filter_map(|p| Some((std::fs::metadata(&p).ok()?.modified().ok()?, p)))
            .collect();
        files.sort_by_key(|f| std::cmp::Reverse(f.0));
        let latest = files.iter().find_map(|(_, p)| {
            let raw = std::fs::read_to_string(p).ok()?;
            let candidate = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
            let header = candidate
                .split("\n---\n")
                .next()
                .unwrap_or("")
                .split("\n## Prompt")
                .next()
                .unwrap_or("");
            let silent_audit = candidate.starts_with("# Cron Job:")
                && header.lines().any(|l| {
                    l.starts_with("**Status:** no_change")
                        || l.starts_with("**Status:** silent")
                        || l.starts_with("Script gate returned `wakeAgent=false`")
                });
            if candidate.trim().is_empty() || silent_audit {
                return None;
            }
            archive_answer(candidate)
        });
        let Some(latest) = latest else {
            continue;
        };
        let latest = clip_to_context_budget(&latest);
        prompt = if is_self {
            let note = hermes_cron::deliveries::previous_output_delivery_note(store, job);
            let intro = format!("{SELF_CONTEXT_INTRO} {note}");
            prepend_block(
                &prompt,
                "Your previous run's output",
                intro.trim_end(),
                &latest,
            )
        } else {
            prepend_block(
                &prompt,
                &format!("Output from job '{source}'"),
                UPSTREAM_CONTEXT_INTRO,
                &latest,
            )
        };
    }
    prompt
}

/// Run a job's pre-run script: `(success, output)` (`scheduler_script._run_job_script`). The
/// script must resolve inside `<home>/scripts/`; it is never shell-executed.
// ponytail: 120 s cap and a plain `python3` for `.py` without `interpreter`; upstream's managed
// store venv selection, claim heartbeat and wake-gate JSON beyond `wakeAgent=false` are not ported.
pub async fn run_job_script(home: &Path, job: &Job) -> Option<(bool, String)> {
    let script = s(job, "script")?;
    Some(run_script(home, script, s(job, "workdir"), s(job, "interpreter")).await)
}

async fn run_script(
    home: &Path,
    script: &str,
    workdir: Option<&str>,
    interpreter: Option<&str>,
) -> (bool, String) {
    let path = match hermes_cron::lifecycle::resolve_runnable_script(home, script) {
        Ok(p) => p,
        Err(e) => return (false, e),
    };
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    let program = if matches!(ext.as_deref(), Some("sh" | "bash")) {
        std::path::PathBuf::from("bash")
    } else if let Some(i) = interpreter.filter(|i| !i.trim().is_empty()) {
        match hermes_cron::lifecycle::resolve_cron_interpreter(i) {
            Ok(p) => p,
            Err(e) => return (false, e),
        }
    } else {
        std::path::PathBuf::from(if cfg!(windows) { "python" } else { "python3" })
    };
    let mut cmd = tokio::process::Command::new(program);
    cmd.arg(&path)
        .current_dir(workdir.map_or_else(
            || path.parent().unwrap_or(home).to_path_buf(),
            std::path::PathBuf::from,
        ))
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null());
    let redact = |b: &[u8]| {
        hermes_tools::redact::redact_sensitive_text(
            String::from_utf8_lossy(b).trim(),
            Default::default(),
        )
    };
    match tokio::time::timeout(SCRIPT_TIMEOUT, cmd.output()).await {
        Ok(Ok(out)) => {
            let (stdout, stderr) = (redact(&out.stdout), redact(&out.stderr));
            if out.status.success() {
                return (true, stdout);
            }
            let code = out
                .status
                .code()
                .map_or_else(|| "signal".to_string(), |c| c.to_string());
            let mut parts = vec![format!("Script exited with code {code}")];
            if !stderr.is_empty() {
                parts.push(format!("stderr:\n{stderr}"));
            }
            if !stdout.is_empty() {
                parts.push(format!("stdout:\n{stdout}"));
            }
            (false, parts.join("\n"))
        }
        Ok(Err(e)) => (false, format!("Script execution failed: {e}")),
        Err(_) => (
            false,
            format!(
                "Script timed out after {}s: {}",
                SCRIPT_TIMEOUT.as_secs(),
                path.display()
            ),
        ),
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
    let prompt = inject_context_from(store, job, prompt);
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
            // `cron_<job>_<time>`, as upstream: runs of a job share the prompt cache, and an MCP
            // server with `session_meta` can tell the job.
            let session = format!(
                "cron_{}_{}",
                s(&job, "id").unwrap_or("job"),
                chrono::Local::now().format("%Y%m%d_%H%M%S")
            );
            let (final_text, outcome, err) = m
                .run_detached_turn(&session, "cron", &prompt, model, provider)
                .await;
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

    // --- test_delivery_failure_visibility.py ---
    const REFUSAL: &str = "Bad Request: can't parse entities: unsupported start tag";

    fn continuity_job(store: &CronStore, archive: &str) -> String {
        let job = store
            .create_job(hermes_cron::CreateJob {
                prompt: Some("Daily dashboard".into()),
                schedule: "every 1h".into(),
                context_from: json!("self"),
                ..Default::default()
            })
            .unwrap();
        let id = job["id"].as_str().unwrap().to_string();
        let dir = store.job_output_dir(&id).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("2026-12-07_08-00-00.md"), archive).unwrap();
        id
    }

    fn finish(store: &CronStore, id: &str, outcome: &str) {
        let run = hermes_cron::ledger::create_execution(store, id, "builtin", None).unwrap();
        hermes_cron::ledger::finish_execution(
            store,
            run["id"].as_str().unwrap(),
            true,
            None,
            Some(outcome),
            false,
        )
        .unwrap();
    }

    #[test]
    fn silent_run_keeps_the_last_delivery_error() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CronStore::open(tmp.path());
        let job = store
            .create_job(hermes_cron::CreateJob {
                prompt: Some("p".into()),
                schedule: "every 1h".into(),
                deliver: Some("telegram:fixture".into()),
                ..Default::default()
            })
            .unwrap();
        let id = job["id"].as_str().unwrap();
        let err = || store.get_job(id).unwrap().unwrap()["last_delivery_error"].clone();
        let mark = |m: hermes_cron::MarkRun| store.mark_job_run(id, &m).unwrap();
        mark(hermes_cron::MarkRun {
            success: true,
            delivery_error: Some(REFUSAL.into()),
            ..Default::default()
        });
        mark(hermes_cron::MarkRun {
            success: true,
            silent: true,
            ..Default::default()
        });
        assert!(err().as_str().unwrap().contains(REFUSAL));
        mark(hermes_cron::MarkRun {
            success: true,
            status: Some("delivery_queued".into()),
            ..Default::default()
        });
        assert!(err().as_str().unwrap().contains(REFUSAL));
        mark(hermes_cron::MarkRun {
            success: true,
            ..Default::default()
        });
        assert!(err().is_null());
    }

    #[test]
    fn continuity_says_the_previous_output_was_never_delivered() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CronStore::open(tmp.path());
        let id = continuity_job(&store, "Dashboard <<< items");
        finish(&store, &id, "failed");
        store
            .mark_job_run(
                &id,
                &hermes_cron::MarkRun {
                    success: true,
                    delivery_error: Some(REFUSAL.into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let job = store.get_job(&id).unwrap().unwrap();
        let p = build_job_prompt(tmp.path(), &store, &job, None, None).unwrap();
        assert!(p.contains("Dashboard <<< items"));
        assert!(
            p.contains("NOT delivered") && p.contains("can't parse entities"),
            "{p}"
        );
    }

    #[test]
    fn continuity_adds_no_caveat_after_a_delivered_run() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CronStore::open(tmp.path());
        let id = continuity_job(&store, "Dashboard items");
        finish(&store, &id, "delivered");
        let job = store.get_job(&id).unwrap().unwrap();
        let p = build_job_prompt(tmp.path(), &store, &job, None, None).unwrap();
        assert!(p.contains("Dashboard items"));
        assert!(!p.to_lowercase().contains("not delivered") && !p.contains("never confirmed"));
    }

    #[test]
    fn continuity_caveat_survives_a_long_quiet_stretch() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CronStore::open(tmp.path());
        let id = continuity_job(&store, "Dashboard <<< items");
        finish(&store, &id, "failed");
        for _ in 0..60 {
            finish(&store, &id, "suppressed");
        }
        let job = store.get_job(&id).unwrap().unwrap();
        let p = build_job_prompt(tmp.path(), &store, &job, None, None).unwrap();
        assert!(p.contains("Dashboard <<< items") && p.contains("NOT delivered"));
    }

    #[test]
    fn archive_answer_reads_frames_and_legacy() {
        let framed = "# Cron Job: x\n\n**Prompt Characters:** 5\n## Prompt\n\nhello\n\n**Response Characters:** 6\n## Response\n\nanswer\n";
        assert_eq!(archive_answer(framed).as_deref(), Some("answer"));
        let truncated = "**Prompt Characters:** 5\n## Prompt\n\nhello\n\n**Response Characters:** 60\n## Response\n\nanswer\n";
        assert_eq!(archive_answer(truncated), None);
        assert_eq!(
            archive_answer("## Prompt\n\n## Response quoted\n\n## Response\n\nlast").as_deref(),
            Some("last")
        );
        assert_eq!(archive_answer("## Response\n\n[SILENT]"), None);
    }

    #[tokio::test]
    async fn job_script_outside_scripts_dir_is_refused() {
        let home = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let marker = other.path().join("ran");
        let x = other.path().join("x.sh");
        std::fs::write(&x, format!("touch {}", marker.display())).unwrap();
        for script in [
            x.display().to_string(),
            format!("touch {}", marker.display()),
        ] {
            let job: Job = json!({"id": "j", "script": script})
                .as_object()
                .unwrap()
                .clone();
            let (ok, msg) = run_job_script(home.path(), &job).await.unwrap();
            assert!(!ok, "{msg}");
        }
        assert!(!marker.exists());
        let job: Job = json!({"id": "j", "script": "x.py", "interpreter": "/bin/sh"})
            .as_object()
            .unwrap()
            .clone();
        std::fs::write(home.path().join("scripts/x.py"), "print(1)").unwrap();
        let (ok, msg) = run_job_script(home.path(), &job).await.unwrap();
        assert!(!ok && msg.starts_with("Interpreter must be"), "{msg}");
    }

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
}
