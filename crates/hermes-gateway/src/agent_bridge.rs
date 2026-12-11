//! The real [`AgentFactory`]: one `hermes_agent::Agent` per live session.

use crate::agent::{
    AgentControl, AgentFactory, AgentSpec, ClarifyQuestion, SessionAgent, TurnOutcome, TurnRequest,
};
use crate::platform::BoxFut;
use hermes_agent::{Agent, AgentOptions, Control, TurnInput};
use hermes_tools::spec::{ClarifyFn, ClarifyQuestion as ToolQuestion, ClarifyReply};
use serde_json::{Map, Value};
use std::sync::Arc;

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

struct Bridged(Agent);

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
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<hermes_agent::Event>();
            let out = req.events;
            let forward = tokio::spawn(async move {
                while let Some(ev) = rx.recv().await {
                    if let Ok(v) = serde_json::to_value(&ev) {
                        let _ = out.send(v);
                    }
                }
            });
            let r = self.0.run_turn(input, tx).await;
            let _ = forward.await;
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
        Arc::new(Ctl(self.0.control()))
    }
    fn session_id(&self) -> String {
        self.0.session_id().to_string()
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
                let secrets = hermes_agent::runtime::Secrets::load(&o.home);
                let env = |k: &str| secrets.get(k);
                let home_display = o.home.display().to_string();
                let ctx = hermes_llm::resolve::Ctx {
                    config: &o.config,
                    env: &env,
                    home_display: &home_display,
                };
                let req = hermes_llm::resolve::Request {
                    requested: spec.provider.clone().unwrap_or_default(),
                    explicit_api_key: spec.api_key.unwrap_or_default(),
                    explicit_base_url: spec.base_url.unwrap_or_default(),
                    target_model: spec.model.clone().unwrap_or_default(),
                };
                o.runtime = Some(
                    hermes_llm::resolve::resolve_runtime_provider(&ctx, &req)
                        .map_err(|e| e.to_string())?,
                );
            }
            o.model = spec.model;
            o.provider = spec.provider;
            o.enabled_toolsets = spec.enabled_toolsets;
            o.approval_prompt = spec.approval;
            o.clarify = spec.clarify.map(clarify_fn);
            o.ephemeral_system_prompt = spec.ephemeral_system_prompt;
            let agent = Agent::new(o).await.map_err(|e| e.to_string())?;
            Ok(Box::new(Bridged(agent)) as Box<dyn SessionAgent>)
        })
    })
}
