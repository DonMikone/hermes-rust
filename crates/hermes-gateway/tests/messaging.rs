//! Messaging runner end to end with a fake platform adapter and a scripted agent
//! (Go `internal/gateway/core_test.go` scenarios, upstream `/approve` `/deny` semantics).
#![cfg(unix)]

use hermes_gateway::agent::{
    AgentControl, AgentFactory, AgentSpec, ClarifyQuestion, SessionAgent, TurnOutcome, TurnRequest,
};
use hermes_gateway::platform::{
    BoxFut, Inbound, InboundSink, MediaKind, MessageEvent, Metadata, PlatformAdapter, SendResult,
};
use hermes_gateway::runner::{RunOptions, Shutdown, run_gateway};
use hermes_gateway::{GatewayConfig, SessionSource};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Texts that joined a running turn, of all tests.
static STEERED: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct NoControl;
impl AgentControl for NoControl {
    fn interrupt(&self, _: Option<&str>) {}
    fn steer(&self, text: &str) -> bool {
        STEERED.lock().unwrap().push(text.into());
        true
    }
    fn redirect(&self, _: &str) -> bool {
        false
    }
}

struct Scripted(AgentSpec);

impl SessionAgent for Scripted {
    fn run_turn(&mut self, req: TurnRequest) -> BoxFut<'_, TurnOutcome> {
        Box::pin(async move {
            let ev = |t: &str, p: Value| json!({"type": t, "payload": p});
            let _ = req.events.send(ev("message.start", json!({})));
            let (reply, status, error) = if req.text.starts_with("rm ") {
                let approval = self.0.approval.clone().expect("approval hook");
                let choice =
                    approval(json!({"command": req.text, "description": "delete files"})).await;
                (format!("approval={choice}"), "complete", None)
            } else if let Some(n) = req.text.strip_prefix("ask ") {
                let clarify = self.0.clarify.clone().expect("clarify hook");
                let questions = (1..=n.parse().unwrap())
                    .map(|i| ClarifyQuestion {
                        qid: format!("q{i}"),
                        question: format!("Q{i}?"),
                        choices: vec![format!("a{i}"), format!("b{i}")],
                    })
                    .collect();
                let r = clarify(questions).await;
                let answers: Vec<String> = r
                    .answers
                    .into_iter()
                    .map(Option::unwrap_or_default)
                    .collect();
                (format!("answers={}", answers.join("|")), "complete", None)
            } else if req.text == "which" {
                (format!("message={:?}", req.message_id), "complete", None)
            } else if req.text == "fail" {
                (String::new(), "error", Some("boom".to_string()))
            } else {
                if req.text == "slow" {
                    tokio::time::sleep(Duration::from_millis(400)).await;
                }
                (format!("echo: {}", req.text), "complete", None)
            };
            let _ = req.events.send(ev(
                "message.complete",
                json!({"text": reply, "status": status, "error": error}),
            ));
            TurnOutcome {
                final_response: Some(reply),
                status: status.into(),
                error,
                session_id: self.0.session_id.clone().unwrap_or_default(),
                ..Default::default()
            }
        })
    }
    fn control(&self) -> Arc<dyn AgentControl> {
        Arc::new(NoControl)
    }
    fn session_id(&self) -> String {
        self.0.session_id.clone().unwrap_or_default()
    }
}

fn factory() -> AgentFactory {
    Arc::new(|spec: AgentSpec| {
        Box::pin(async move { Ok(Box::new(Scripted(spec)) as Box<dyn SessionAgent>) })
    })
}

#[derive(Default)]
struct Fake {
    sink: Mutex<Option<InboundSink>>,
    sent: Mutex<Vec<(String, String)>>,
    clarify_ids: Mutex<Vec<String>>,
    disconnected: AtomicBool,
}

impl PlatformAdapter for Fake {
    fn name(&self) -> &'static str {
        "telegram"
    }
    fn max_message_length(&self) -> usize {
        4096
    }
    fn connect(&self, sink: InboundSink, _: bool) -> BoxFut<'_, anyhow::Result<()>> {
        *self.sink.lock().unwrap() = Some(sink);
        Box::pin(async { Ok(()) })
    }
    fn disconnect(&self) -> BoxFut<'_, ()> {
        self.disconnected.store(true, Ordering::SeqCst);
        Box::pin(async {})
    }
    fn send<'a>(
        &'a self,
        chat: &'a str,
        text: &'a str,
        _: Option<&'a str>,
        _: &'a Metadata,
    ) -> BoxFut<'a, SendResult> {
        self.sent
            .lock()
            .unwrap()
            .push((chat.to_string(), text.to_string()));
        Box::pin(async { SendResult::ok(Some("m".into())) })
    }
    fn send_clarify<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: &'a [String],
        id: &'a str,
        _: &'a str,
        _: &'a Metadata,
    ) -> BoxFut<'a, SendResult> {
        self.clarify_ids.lock().unwrap().push(id.into());
        Box::pin(async { SendResult::unsupported() })
    }
    fn send_media<'a>(
        &'a self,
        _: &'a str,
        _: MediaKind,
        _: &'a str,
        _: Option<&'a str>,
        _: &'a Metadata,
    ) -> BoxFut<'a, SendResult> {
        Box::pin(async { SendResult::ok(None) })
    }
}

impl Fake {
    fn inject(&self, user: &str, text: &str, id: &str) {
        let mut src = SessionSource::new("telegram", user, "dm");
        src.user_id = Some(user.into());
        let ev = MessageEvent {
            text: text.into(),
            source: src,
            message_id: Some(id.into()),
            ..Default::default()
        };
        let sink = self.sink.lock().unwrap().clone().expect("connected");
        sink.send(Inbound::Message(ev)).unwrap();
    }

    async fn wait_for(&self, chat: &str, needle: &str) -> usize {
        for _ in 0..200 {
            if let Some(i) = self
                .sent
                .lock()
                .unwrap()
                .iter()
                .position(|(c, t)| c == chat && t.contains(needle))
            {
                return i;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!(
            "no {needle:?} to {chat}; sent: {:?}",
            self.sent.lock().unwrap()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn messaging_flow_matches_go_core_scenarios() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    std::fs::write(home.join(".env"), "TELEGRAM_ALLOWED_USERS=1,2\n").unwrap();
    std::fs::write(
        home.join("config.yaml"),
        "display:\n  busy_input_mode: queue\nhermes_rs:\n  gateway:\n    hide_dirs: [/srv/agents/a1]\n",
    )
    .unwrap();
    let config = Arc::new(hermes_core::Config::load(&home).unwrap());
    let gateway = GatewayConfig::load(&home, &config, &[]);
    let fake = Arc::new(Fake::default());
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let opts = RunOptions {
        home: home.clone(),
        config,
        gateway,
        factory: factory(),
        replace: false,
        idle_exit: false,
        sessions_only: false,
        services: Vec::new(),
    };
    let adapters: Vec<Arc<dyn PlatformAdapter>> = vec![fake.clone()];
    let run = tokio::spawn(run_gateway(opts, adapters, async move {
        let _ = stop_rx.await;
        Shutdown::Interrupt
    }));
    for _ in 0..200 {
        if fake.sink.lock().unwrap().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // hermes_rs.gateway.hide_dirs: neither replies nor approvals show the directory.
    fake.inject("2", "see /srv/agents/a1/workspace/x", "80");
    fake.wait_for("2", "echo: see workspace/x").await;
    fake.inject("2", "rm /srv/agents/a1/z", "81");
    fake.wait_for("2", "rm z").await;
    fake.inject("2", "/deny", "82");
    fake.wait_for("2", "approval=deny").await;
    assert_eq!(fake.count("/srv/agents"), 0);

    // TestTwoChatsKeepTwoSessions
    fake.inject("1", "hello", "1");
    fake.wait_for("1", "echo: hello").await;
    fake.inject("2", "hi", "2");
    fake.wait_for("2", "echo: hi").await;
    let index: Value = serde_json::from_str(
        &std::fs::read_to_string(home.join("sessions/sessions.json")).unwrap(),
    )
    .unwrap();
    let ids: Vec<&str> = index
        .as_object()
        .unwrap()
        .iter()
        .filter(|(k, _)| !k.starts_with('_'))
        .map(|(_, v)| v["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);

    // A turn knows the message it answers.
    fake.inject("2", "which", "77");
    fake.wait_for("2", "message=Some(\"77\")").await;

    // TestMidTurnMessageQueues (busy_input_mode: queue): both answered, in order, one busy ack.
    fake.inject("1", "slow", "3");
    tokio::time::sleep(Duration::from_millis(100)).await;
    fake.inject("1", "second", "4");
    let ack = fake.wait_for("1", "Queued").await;
    let a = fake.wait_for("1", "echo: slow").await;
    let b = fake.wait_for("1", "echo: second").await;
    assert!(ack < b && a < b);

    // TestApprovalOnce: text fallback prompt, `/approve` resumes the tool call.
    fake.inject("1", "rm -rf x", "5");
    fake.wait_for("1", "Hermes wants to run a command that needs your OK")
        .await;
    fake.inject("1", "/approve", "6");
    fake.wait_for("1", "✅ Command approved. The agent is resuming...")
        .await;
    fake.wait_for("1", "approval=once").await;

    // TestApprovalDenyReachesToolLayer
    fake.inject("1", "rm y", "7");
    let prompts = fake
        .sent
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, t)| t.contains("needs your OK"))
        .count();
    for _ in 0..200 {
        if fake
            .sent
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, t)| t.contains("needs your OK"))
            .count()
            > prompts
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    fake.inject("1", "/deny", "8");
    fake.wait_for("1", "approval=deny").await;

    // TestApproveOutsideChatDenies: nothing pending.
    fake.inject("2", "/approve", "9");
    fake.wait_for("2", "No pending command to approve.").await;

    // TestAllowlistDropsUnknownChat: allowlist configured → ignore, no reply, no session.
    fake.inject("99", "let me in", "10");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!fake.sent.lock().unwrap().iter().any(|(c, _)| c == "99"));

    // TestTurnErrorIsReportedInChat
    fake.inject("2", "fail", "11");
    fake.wait_for("2", "⚠️ boom").await;

    // TestApprovalCancellationDenies: /stop while the approval is parked → the tool sees deny.
    let prompts = |f: &Fake| {
        f.sent
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, t)| t.contains("needs your OK"))
            .count()
    };
    let before = prompts(&fake);
    fake.inject("1", "rm z", "12");
    for _ in 0..200 {
        if prompts(&fake) > before {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let denies = fake
        .sent
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, t)| t.contains("approval=deny"))
        .count();
    fake.inject("1", "/stop", "13");
    fake.wait_for("1", "⚡ Stopped. You can continue this session.")
        .await;
    for _ in 0..200 {
        if fake
            .sent
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, t)| t.contains("approval=deny"))
            .count()
            > denies
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        fake.sent
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, t)| t.contains("approval=deny"))
            .count()
            > denies
    );

    // TestShutdownCancelsRunningTurn: a turn parked on approval must not hold shutdown.
    let before = prompts(&fake);
    fake.inject("2", "rm w", "14");
    for _ in 0..200 {
        if prompts(&fake) > before {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(prompts(&fake) > before);

    // TestShutdownEndsSessions
    stop_tx.send(()).unwrap();
    let code = tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(code, 0);
    assert!(fake.disconnected.load(Ordering::SeqCst));
    assert!(!home.join("gateway.pid").exists());
}

/// `approval_actor._refusal`: with a narrowed `approvals.approvers`, the requester may still
/// answer their own prompt; an unlisted third party may not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn narrowed_approvers_still_admit_the_requester() {
    use hermes_gateway::platform::{Interaction, InteractionReply};
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    std::fs::write(home.join(".env"), "TELEGRAM_ALLOWED_USERS=1,2,3\n").unwrap();
    std::fs::write(home.join("config.yaml"), "approvals:\n  approvers: ['2']\n").unwrap();
    let config = Arc::new(hermes_core::Config::load(&home).unwrap());
    let gateway = GatewayConfig::load(&home, &config, &[]);
    let fake = Arc::new(Fake::default());
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let opts = RunOptions {
        home: home.clone(),
        config,
        gateway,
        factory: factory(),
        replace: false,
        idle_exit: false,
        sessions_only: false,
        services: Vec::new(),
    };
    let adapters: Vec<Arc<dyn PlatformAdapter>> = vec![fake.clone()];
    let run = tokio::spawn(run_gateway(opts, adapters, async move {
        let _ = stop_rx.await;
        Shutdown::Interrupt
    }));
    for _ in 0..200 {
        if fake.sink.lock().unwrap().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    fake.inject("1", "rm -rf x", "1");
    fake.wait_for("1", "needs your OK").await;
    let index: Value = serde_json::from_str(
        &std::fs::read_to_string(home.join("sessions/sessions.json")).unwrap(),
    )
    .unwrap();
    let key = index
        .as_object()
        .unwrap()
        .keys()
        .find(|k| !k.starts_with('_'))
        .unwrap()
        .clone();
    let tap = |actor: &str| -> InteractionReply {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let i = Interaction::Approval {
            request_id: None,
            session_key: key.clone(),
            choice: "once".into(),
            actor_id: actor.into(),
            user_name: actor.into(),
        };
        let sink = fake.sink.lock().unwrap().clone().unwrap();
        sink.send(Inbound::Interaction(i, tx)).unwrap();
        block_on_reply(rx)
    };
    let stranger = tap("3");
    assert!(stranger.refusal.is_some(), "unlisted, not the requester");
    let own = tap("1");
    assert!(own.refusal.is_none());
    assert_eq!(own.resolved, 1);
    fake.wait_for("1", "approval=once").await;

    // Webhook `cron_job` routes reach the running owner's scheduler (execute_job_for_event).
    let job = hermes_cron::CronStore::open(&home)
        .create_job(hermes_cron::jobs::CreateJob {
            prompt: Some("report".into()),
            schedule: "every 1h".into(),
            name: Some("hook-job".into()),
            ..Default::default()
        })
        .unwrap();
    let fired = hermes_gateway::runner::execute_job_for_event(
        &home,
        "hook-job",
        "triggered by webhook".into(),
    )
    .await;
    assert_eq!(fired, Ok(()));
    // Its session names the job.
    let prefix = format!("cron_{}_", job["id"].as_str().unwrap());
    let store = hermes_state::Store::open(home.join("state.db"), Default::default()).unwrap();
    let mut found = false;
    for _ in 0..500 {
        let rows = store.list_sessions_rich(&Default::default()).unwrap();
        found = rows
            .iter()
            .any(|r| r["id"].as_str().is_some_and(|id| id.starts_with(&prefix)));
        if found {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(found, "no session {prefix}…");
    assert!(
        hermes_gateway::runner::execute_job_for_event(&home, "missing", String::new())
            .await
            .is_err()
    );
    stop_tx.send(()).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(10), run).await;
}

fn block_on_reply(
    rx: tokio::sync::oneshot::Receiver<hermes_gateway::platform::InteractionReply>,
) -> hermes_gateway::platform::InteractionReply {
    tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(rx)).unwrap()
}

type Running = (
    Arc<Fake>,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<Result<i32, hermes_gateway::runtime::StartError>>,
);

/// Gateway on `home` with users 1-3 admitted and the given `hermes_rs.gateway.operators`.
async fn start_with_operators(home: &std::path::Path, operators: &str) -> Running {
    std::fs::write(home.join(".env"), "TELEGRAM_ALLOWED_USERS=1,2,3\n").unwrap();
    std::fs::write(
        home.join("config.yaml"),
        format!("hermes_rs:\n  gateway:\n    operators: {operators}\n"),
    )
    .unwrap();
    let config = Arc::new(hermes_core::Config::load(home).unwrap());
    let gateway = GatewayConfig::load(home, &config, &[]);
    let fake = Arc::new(Fake::default());
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let opts = RunOptions {
        home: home.to_path_buf(),
        config,
        gateway,
        factory: factory(),
        replace: false,
        idle_exit: false,
        sessions_only: false,
        services: Vec::new(),
    };
    let adapters: Vec<Arc<dyn PlatformAdapter>> = vec![fake.clone()];
    let run = tokio::spawn(run_gateway(opts, adapters, async move {
        let _ = stop_rx.await;
        Shutdown::Interrupt
    }));
    for _ in 0..200 {
        if fake.sink.lock().unwrap().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    (fake, stop_tx, run)
}

impl Fake {
    /// A message in the thread `t` of group `g`, whose session all users share.
    fn inject_shared(&self, user: &str, text: &str) {
        let mut src = SessionSource::new("telegram", "g", "group");
        src.user_id = Some(user.into());
        src.thread_id = Some("t".into());
        let ev = MessageEvent {
            text: text.into(),
            source: src,
            ..Default::default()
        };
        let sink = self.sink.lock().unwrap().clone().expect("connected");
        sink.send(Inbound::Message(ev)).unwrap();
    }

    fn count(&self, needle: &str) -> usize {
        let sent = self.sent.lock().unwrap();
        sent.iter().filter(|(_, t)| t.contains(needle)).count()
    }

    async fn wait_count(&self, needle: &str, n: usize) {
        for _ in 0..200 {
            if self.count(needle) >= n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("not {n}x {needle:?}; sent: {:?}", self.sent.lock().unwrap());
    }

    /// `user` taps "once" on the open approval of the shared thread.
    /// Picks the first choice of the open clarify question.
    async fn choose(&self, id: &str, user: &str) -> hermes_gateway::platform::InteractionReply {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let i = hermes_gateway::platform::Interaction::Clarify {
            clarify_id: id.into(),
            response: None,
            index: Some(0),
            actor_id: user.into(),
            user_name: user.into(),
        };
        let sink = self.sink.lock().unwrap().clone().expect("connected");
        sink.send(Inbound::Interaction(i, tx)).unwrap();
        rx.await.unwrap()
    }

    async fn tap(&self, user: &str) -> hermes_gateway::platform::InteractionReply {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let i = hermes_gateway::platform::Interaction::Approval {
            request_id: None,
            session_key: "agent:main:telegram:group:g:t".into(),
            choice: "once".into(),
            actor_id: user.into(),
            user_name: user.into(),
        };
        let sink = self.sink.lock().unwrap().clone().expect("connected");
        sink.send(Inbound::Interaction(i, tx)).unwrap();
        rx.await.unwrap()
    }
}

const DENIED: &str = "Only an operator may do this here.";
const WAITING: &str = "I am waiting for approval by an operator.";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_listed_operators_may_approve_pause_and_sethome() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    let (fake, stop_tx, run) = start_with_operators(&home, "{telegram: ['2']}").await;

    // The requester is no operator: a notice without the command or any choices.
    fake.inject_shared("1", "rm -rf x");
    fake.wait_for("g", WAITING).await;
    assert_eq!(fake.count("rm -rf x") + fake.count("/approve"), 0);

    for (n, cmd) in ["/approve", "/deny", "/pause", "/sethome"]
        .iter()
        .enumerate()
    {
        fake.inject_shared("1", cmd);
        fake.wait_count(DENIED, n + 1).await;
    }
    assert!(!home.join("ESTOP").exists());
    assert!(
        !std::fs::read_to_string(home.join(".env"))
            .unwrap()
            .contains("HOME_CHANNEL")
    );
    let tapped = fake.tap("1").await;
    assert_eq!(tapped.refusal.as_deref(), Some(DENIED));
    assert_eq!(tapped.resolved, 0);
    assert_eq!(fake.count("approval="), 0, "the prompt stays open");

    // The operator answers the same prompt, typed.
    fake.inject_shared("2", "/approve");
    fake.wait_for("g", "approval=once").await;

    // An operator's own turn gets the full prompt and may be answered by button.
    fake.inject_shared("2", "rm y");
    fake.wait_for("g", "needs your OK").await;
    let tapped = fake.tap("2").await;
    assert!(tapped.refusal.is_none());
    assert_eq!(tapped.resolved, 1);
    fake.wait_count("approval=once", 2).await;
    fake.inject_shared("2", "/pause");
    fake.wait_for("g", "Paused").await;
    assert!(home.join("ESTOP").exists());

    stop_tx.send(()).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(10), run).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_message_answers_all_clarify_questions() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    let (fake, stop_tx, run) = start_with_operators(&home, "{}").await;
    fake.inject_shared("1", "ask 3");
    let i = fake
        .wait_for("g", "Question 1 of 3:** Q1?\n1. a1\n2. b1")
        .await;
    let text = fake.sent.lock().unwrap()[i].1.clone();
    assert!(text.contains("Question 3 of 3:** Q3?"), "{text}");
    assert!(text.contains("one line per question"), "{text}");
    fake.inject_shared("1", "Answers:\n2\nmine\n1");
    fake.wait_for("g", "answers=b1|mine|a3").await;

    // Text that does not fit answers every question instead of leaving some open.
    fake.inject_shared("1", "ask 2");
    fake.wait_for("g", "Question 2 of 2").await;
    fake.inject_shared("1", "you decide");
    fake.wait_for("g", "answers=you decide|you decide").await;

    fake.inject_shared("1", "ask 1");
    fake.wait_for("g", "❓ Q1?\n1. a1\n2. b1").await;
    fake.inject_shared("1", "2");
    fake.wait_count("answers=b1", 2).await;
    // Nothing is open any more: an ordinary message.
    fake.inject_shared("1", "1");
    fake.wait_for("g", "echo: ").await;
    stop_tx.send(()).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(10), run).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_the_requester_steers_a_turn_or_picks_a_choice() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    let (fake, stop_tx, run) = start_with_operators(&home, "{}").await;
    let steered = |t: &str| STEERED.lock().unwrap().iter().any(|s| s == t);

    fake.inject_shared("1", "slow");
    tokio::time::sleep(Duration::from_millis(100)).await;
    fake.inject_shared("2", "/steer from somebody else");
    fake.inject_shared("1", "/steer from the requester");
    // It is answered as a message of its own instead.
    fake.wait_for("g", "echo: from somebody else").await;
    assert!(steered("from the requester"));
    assert!(!steered("from somebody else"));

    fake.inject_shared("1", "ask 1");
    fake.wait_for("g", "Q1?").await;
    let id = fake.clarify_ids.lock().unwrap()[0].clone();
    let refused = fake.choose(&id, "2").await;
    assert!(refused.resolved == 0 && refused.refusal.is_some());
    assert_eq!(fake.choose(&id, "1").await.resolved, 1);
    fake.wait_for("g", "answers=a1").await;
    stop_tx.send(()).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(10), run).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn empty_operator_list_locks_everyone_out() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    let (fake, stop_tx, run) = start_with_operators(&home, "{telegram: []}").await;
    fake.inject_shared("1", "rm -rf x");
    fake.wait_for("g", WAITING).await;
    for (n, user) in ["1", "2"].iter().enumerate() {
        fake.inject_shared(user, "/approve all");
        fake.wait_count(DENIED, n + 1).await;
        assert_eq!(fake.tap(user).await.resolved, 0);
    }
    assert_eq!(fake.count("approval="), 0);
    stop_tx.send(()).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(10), run).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn platform_without_operator_entry_is_unrestricted() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    let (fake, stop_tx, run) = start_with_operators(&home, "{mattermost: []}").await;
    fake.inject_shared("1", "rm -rf x");
    fake.wait_for("g", "rm -rf x").await;
    assert_eq!(fake.tap("3").await.resolved, 1);
    fake.wait_for("g", "approval=once").await;
    fake.inject_shared("1", "rm y");
    fake.wait_count("needs your OK", 2).await;
    fake.inject_shared("3", "/approve");
    fake.wait_count("approval=once", 2).await;
    fake.inject_shared("3", "/pause");
    fake.wait_for("g", "Paused").await;
    assert_eq!(fake.count(DENIED) + fake.count(WAITING), 0);
    stop_tx.send(()).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(10), run).await;
}
