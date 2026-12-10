//! Contract: runtime-provider resolution, `resolve_runtime_with_fallback`, fallback-chain
//! normalization and auxiliary task routing, replayed against upstream verdicts recorded by
//! `fixtures/gen/record_resolution.py` (fresh HOME/HERMES_HOME per scenario).

use hermes_core::Config;
use hermes_llm::auxiliary::{self, Overrides};
use hermes_llm::fallback;
use hermes_llm::resolve::{self, Ctx, Request};
use serde_json::{Map, Value, json};
use std::collections::HashMap;

fn config(yaml: &str) -> Config {
    let mut tree = hermes_core::config::defaults().clone();
    if !yaml.trim().is_empty() {
        hermes_core::config::deep_merge(&mut tree, hermes_core::yaml11::parse(yaml).unwrap());
    }
    Config { tree }
}

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}

fn runtime_json(rt: &resolve::Runtime, expect: &Value) -> Value {
    let mut o = Map::new();
    o.insert("provider".into(), json!(rt.provider));
    o.insert("api_mode".into(), json!(rt.api_mode));
    o.insert("base_url".into(), json!(rt.base_url));
    o.insert("api_key".into(), json!(rt.api_key));
    o.insert("requested_provider".into(), json!(rt.requested_provider));
    // Upstream sets `model` only on custom-entry routes; ours always carries the model to send.
    if expect.get("model").is_some() {
        o.insert("model".into(), json!(rt.model));
    }
    if !rt.extra_headers.is_empty() {
        let h: Map<String, Value> = rt
            .extra_headers
            .iter()
            .map(|(k, v)| (k.clone(), json!(v)))
            .collect();
        o.insert("extra_headers".into(), Value::Object(h));
    }
    if !rt.extra_body.is_empty() {
        o.insert("extra_body".into(), Value::Object(rt.extra_body.clone()));
    }
    if !rt.capabilities.is_empty() {
        o.insert(
            "capabilities".into(),
            Value::Object(rt.capabilities.clone()),
        );
    }
    Value::Object(o)
}

fn err_json(e: &resolve::ResolveError) -> Value {
    json!({"error": {"auth": e.auth, "code": e.code, "message": e.message}})
}

#[test]
fn resolution_matches_upstream() {
    let records: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/resolution_upstream.json")).unwrap();
    let mut failures = Vec::new();
    for r in &records {
        let name = s(r, "name");
        let cfg = config(&s(r, "config"));
        let env: HashMap<String, String> = r["env"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string()))
            .collect();
        let lookup = |k: &str| env.get(k).cloned();
        let ctx = Ctx {
            config: &cfg,
            env: &lookup,
            home_display: "~/.hermes",
        };
        let args = &r["args"];
        let mut expect = r["expect"].clone();
        let got = match s(r, "kind").as_str() {
            "resolve" | "with_fallback" => {
                let req = Request {
                    requested: s(args, "requested"),
                    explicit_api_key: s(args, "explicit_api_key"),
                    explicit_base_url: s(args, "explicit_base_url"),
                    target_model: s(args, "target_model"),
                };
                if s(r, "kind") == "resolve" {
                    match resolve::resolve_runtime_provider(&ctx, &req) {
                        Ok(rt) => runtime_json(&rt, &expect),
                        Err(e) => err_json(&e),
                    }
                } else {
                    match resolve::resolve_runtime_with_fallback(&ctx, &req) {
                        Ok((rt, entry)) => {
                            let mut v = runtime_json(&rt, &expect);
                            v["fallback_entry"] = entry.map(Value::Object).unwrap_or(Value::Null);
                            v
                        }
                        Err(e) => err_json(&e),
                    }
                }
            }
            "chain" => {
                let (chain, dropped) = fallback::fallback_chain(&cfg);
                json!({"chain": chain, "dropped": dropped})
            }
            _ => {
                let task = s(args, "task");
                let route = auxiliary::resolve_task_route(&ctx, &task, &Overrides::default());
                // Python dict ordering: compare the reasoning fold as a set of keys.
                if let Some(eb) = expect.get_mut("extra_body") {
                    *eb = Value::Object(eb.as_object().unwrap().clone());
                }
                json!({
                    "provider": route.provider, "model": route.model, "base_url": route.base_url,
                    "api_key": route.api_key, "api_mode": route.api_mode,
                    "timeout": auxiliary::effective_timeout(&ctx, &task, None),
                    "extra_body": auxiliary::task_extra_body(&ctx, &task),
                    "transient_retries": auxiliary::transient_retries(&ctx),
                })
            }
        };
        if got != expect {
            failures.push(format!("{name}:\n  got    {got}\n  expect {expect}"));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} differ:\n{}",
        failures.len(),
        records.len(),
        failures.join("\n")
    );
}
