//! The real [`AgentFactory`]: one `hermes_agent::Agent` per live session.

use crate::agent::{
    AgentControl, AgentFactory, AgentSpec, ClarifyQuestion, SessionAgent, TurnOutcome, TurnRequest,
};
use crate::platform::BoxFut;
use hermes_agent::{Agent, AgentOptions, Control, TurnInput};
use hermes_tools::spec::{ClarifyFn, ClarifyQuestion as ToolQuestion, ClarifyReply};
use serde_json::{Map, Value};
use std::sync::Arc;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;

struct Ctl(Arc<Control>);

impl AgentControl for Ctl {
    fn interrupt(&self, message: Option<&str>) {
        self.0.interrupt(message, false, None);
    }
    fn steer(&self, text: &str) -> bool {
        self.0.steer(text)
    }
    fn redirect(&self, text: &str) -> bool {
        self.0.redirect(text)
    }
}

/// What the forwarder delivers to: a turn's own stream while it runs, else the session's.
enum Route {
    Turn(UnboundedSender<Value>),
    /// Every event queued so far went to the turn; later ones go to the session stream.
    Flush(oneshot::Sender<()>),
}

/// The agent's one event channel, drained for its whole life: a turn's events reach that turn's
/// stream; what the agent emits after a turn (a late `session.title`, `review.summary`) reaches the
/// session's stream. Ends once the agent and every task holding its sink are gone.
async fn forward(
    mut rx: UnboundedReceiver<hermes_agent::Event>,
    mut routes: UnboundedReceiver<Route>,
    session: Option<UnboundedSender<Value>>,
) {
    let mut turn: Option<UnboundedSender<Value>> = None;
    let mut routes_open = true;
    let deliver = |turn: &Option<UnboundedSender<Value>>, ev: hermes_agent::Event| {
        if let (Some(to), Ok(v)) = (
            turn.as_ref().or(session.as_ref()),
            serde_json::to_value(&ev),
        ) {
            let _ = to.send(v);
        }
    };
    loop {
        tokio::select! {
            biased;
            r = routes.recv(), if routes_open => match r {
                Some(Route::Turn(to)) => turn = Some(to),
                Some(Route::Flush(ack)) => {
                    while let Ok(ev) = rx.try_recv() {
                        deliver(&turn, ev);
                    }
                    turn = None;
                    let _ = ack.send(());
                }
                None => routes_open = false,
            },
            ev = rx.recv() => match ev {
                Some(ev) => deliver(&turn, ev),
                None => return,
            },
        }
    }
}

struct Bridged {
    agent: Agent,
    sink: hermes_agent::EventSink,
    routes: UnboundedSender<Route>,
}

impl SessionAgent for Bridged {
    fn run_turn(&mut self, req: TurnRequest) -> BoxFut<'_, TurnOutcome> {
        Box::pin(async move {
            let input = match req.content {
                Some(content) => TurnInput {
                    content,
                    persist_content: Some(req.text),
                    ..TurnInput::from(String::new())
                },
                None => TurnInput::from(req.text),
            };
            self.agent.set_turn_message(req.message_id);
            let _ = self.routes.send(Route::Turn(req.events));
            let r = self.agent.run_turn(input, self.sink.clone()).await;
            // The turn's stream closes once its events are delivered; later ones go to the session.
            let (ack, flushed) = oneshot::channel();
            if self.routes.send(Route::Flush(ack)).is_ok() {
                let _ = flushed.await;
            }
            TurnOutcome {
                final_response: r.final_response.clone(),
                status: r.status().to_string(),
                error: r.error.clone(),
                session_id: r.session_id.clone(),
                usage: serde_json::to_value(&r.usage).ok(),
            }
        })
    }
    fn control(&self) -> Arc<dyn AgentControl> {
        Arc::new(Ctl(self.agent.control()))
    }
    fn session_id(&self) -> String {
        self.agent.session_id().to_string()
    }
    fn compress(&mut self, focus: Option<String>) -> BoxFut<'_, Result<bool, String>> {
        Box::pin(async move { Ok(self.agent.compress(focus.as_deref()).await) })
    }
    fn refine(&mut self) -> Result<(), String> {
        // ponytail: reviews memory and skills both; upstream gates skills on `skill_manage`
        // being among the agent's tools.
        hermes_agent::review::spawn(&self.agent, true, true);
        Ok(())
    }
    fn review(&mut self, focus: &str) -> Result<(Value, BoxFut<'static, String>), String> {
        hermes_agent::review_engine::start_review(&self.agent, focus)
    }
    fn side_question(&self, question: &str) -> Option<BoxFut<'static, Result<String, String>>> {
        Some(hermes_agent::side_question::answer_side_question(
            &self.agent,
            question,
        ))
    }
}

fn clarify_fn(hook: crate::agent::ClarifyHook) -> ClarifyFn {
    Arc::new(move |qs: Vec<ToolQuestion>| {
        let hook = hook.clone();
        Box::pin(async move {
            let ids: Vec<String> = qs.iter().map(|q| q.qid.clone()).collect();
            let asked = qs
                .into_iter()
                .map(|q| ClarifyQuestion {
                    qid: q.qid,
                    question: q.question,
                    choices: q.choices.unwrap_or_default(),
                })
                .collect();
            let resp = hook(asked).await;
            let mut answers = Map::new();
            for (qid, a) in ids.into_iter().zip(resp.answers) {
                if let Some(a) = a {
                    answers.insert(qid, Value::String(a));
                }
            }
            Ok(ClarifyReply {
                answers,
                outcome: resp.outcome,
                notice: None,
            })
        })
    })
}

/// The production factory (`hermes-cli` passes it to `gateway run` / the on-demand owner).
pub fn factory() -> AgentFactory {
    Arc::new(|spec: AgentSpec| {
        Box::pin(async move {
            let mut o = AgentOptions::new(spec.home, spec.config, &spec.platform, spec.cwd);
            o.store = spec.store;
            o.session_id = spec.session_id;
            o.interactive = spec.interactive;
            o.gateway_session = spec.gateway_session;
            o.unattended = spec.unattended;
            // Explicit endpoint/key → resolve the runtime like upstream `_apply_provider_runtime`.
            if spec.base_url.is_some() || spec.api_key.is_some() {
                let req = hermes_llm::resolve::Request {
                    requested: spec.provider.clone().unwrap_or_default(),
                    explicit_api_key: spec.api_key.unwrap_or_default(),
                    explicit_base_url: spec.base_url.unwrap_or_default(),
                    target_model: spec.model.clone().unwrap_or_default(),
                };
                let secrets = hermes_agent::runtime::Secrets::load(&o.home);
                o.runtime = Some(
                    hermes_agent::runtime::resolve_route(&o.config, &secrets, &o.home, &req)
                        .map_err(|e| e.to_string())?,
                );
            }
            o.tool_state = spec.tool_state;
            o.checkpoints = spec.checkpoints;
            o.model = spec.model;
            o.provider = spec.provider;
            o.enabled_toolsets = spec.enabled_toolsets;
            o.approval_prompt = spec.approval;
            o.clarify = spec.clarify.map(clarify_fn);
            o.ephemeral_system_prompt = spec.ephemeral_system_prompt;
            o.hooks = spec.hooks;
            let agent = Agent::new(o).await.map_err(|e| e.to_string())?;
            let (sink, rx) = tokio::sync::mpsc::unbounded_channel();
            let (routes, routes_rx) = tokio::sync::mpsc::unbounded_channel();
            tokio::spawn(forward(rx, routes_rx, spec.events));
            Ok(Box::new(Bridged {
                agent,
                sink,
                routes,
            }) as Box<dyn SessionAgent>)
        })
    })
}
