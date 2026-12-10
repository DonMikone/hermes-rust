//! Contract: upstream's own `tests/agent/test_error_classifier*.py` calls, recorded with
//! `fixtures/gen/record_classifier.py` (inputs + verdicts), replayed against the Rust classifier.

use hermes_llm::error::{ApiError, ClassifyCtx, classify};
use serde_json::Value;

/// Records outside hermes-rs scope: Nous anonymous welcome tier (Portal login is out), exception
/// cause chains (no Python exception chaining in Rust), native-Gemini client errors (`error.details`;
/// the native Gemini wire is not ported) and MoA error types.
fn out_of_scope(r: &Value) -> bool {
    r["anonymous"].as_bool() == Some(true)
        || r["has_cause"].as_bool() == Some(true)
        || r["native_details"].as_bool() == Some(true)
        || [
            "GeminiAPIError",
            "MoAPresetNotFoundError",
            "InvalidProviderResponseError",
        ]
        .contains(&r["error_type"].as_str().unwrap_or(""))
}

#[test]
fn classifier_matches_upstream_tests() {
    let records: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/classifier_upstream.json")).unwrap();
    let mut failures = Vec::new();
    let mut checked = 0;
    for (i, r) in records.iter().enumerate() {
        if out_of_scope(r) {
            continue;
        }
        let err = ApiError {
            status: r["status"].as_u64().map(|s| s as u16),
            body: r["body"].as_object().cloned().unwrap_or_default(),
            text: r["text"].as_str().unwrap_or("").into(),
            error_type: r["error_type"].as_str().unwrap_or("").into(),
            headers: r["headers"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|h| {
                    (
                        h[0].as_str().unwrap().to_string(),
                        h[1].as_str().unwrap().to_string(),
                    )
                })
                .collect(),
            os_error: r["os_error"].as_bool().unwrap_or(false),
        };
        let cx = ClassifyCtx {
            provider: r["provider"].as_str().unwrap_or(""),
            model: r["model"].as_str().unwrap_or(""),
            base_url: r["base_url"].as_str().unwrap_or(""),
            approx_tokens: r["approx_tokens"].as_u64().unwrap_or(0),
            context_length: r["context_length"].as_u64().unwrap_or(200_000),
            num_messages: r["num_messages"].as_u64().unwrap_or(0) as usize,
        };
        let got = classify(&err, &cx);
        let e = &r["expect"];
        checked += 1;
        let mut ctx = got.error_context.clone();
        let reset = ctx.remove("reset_at").and_then(|v| v.as_f64());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let mut diffs = Vec::new();
        if got.reason.as_str() != e["reason"] {
            diffs.push(format!("reason {} != {}", got.reason.as_str(), e["reason"]));
        }
        for (k, v) in [
            ("retryable", got.retryable),
            ("should_compress", got.should_compress),
            ("should_rotate_credential", got.should_rotate_credential),
            ("should_fallback", got.should_fallback),
        ] {
            if e[k].as_bool() != Some(v) {
                diffs.push(format!("{k} {v}"));
            }
        }
        if Value::Object(ctx.clone()) != e["error_context"] {
            diffs.push(format!(
                "ctx {} != {}",
                Value::Object(ctx),
                e["error_context"]
            ));
        }
        match (e["reset_in"].as_f64(), reset) {
            (None, None) => {}
            (Some(want), Some(at)) if (at - now - want).abs() <= 3.0 => {}
            (want, got) => diffs.push(format!(
                "reset_in {want:?} vs {:?}",
                got.map(|g| (g - now).round())
            )),
        }
        if got.message != e["message"].as_str().unwrap_or("") {
            diffs.push(format!("message {:?} != {}", got.message, e["message"]));
        }
        if !diffs.is_empty() {
            failures.push(format!(
                "#{i} [{} {}] {}: {}",
                r["status"],
                r["error_type"],
                r["text"]
                    .as_str()
                    .unwrap_or("")
                    .chars()
                    .take(80)
                    .collect::<String>(),
                diffs.join("; ")
            ));
        }
    }
    assert!(checked > 250, "only {checked} records checked");
    assert!(
        failures.is_empty(),
        "{} of {checked} upstream classifier cases diverge:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
