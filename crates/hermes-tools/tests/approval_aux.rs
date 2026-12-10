//! Upstream verdicts of the approval helpers for every input upstream's approval tests feed them
//! (`tools/fixtures/dump_approval_aux.py`): smart-approval comment stripping, the allowlist
//! compound-command check, remote-VCS writes, content-rule keys and `approvals.deny` matching.

use hermes_core::Config;
use hermes_tools::ToolCtx;
use hermes_tools::approval::detection::{
    DetectEnv, detect_content_rule_keys, detect_remote_writes, with_env,
};
use hermes_tools::approval::{floors, smart};
use serde_json::{Value, json};
use std::sync::Arc;

#[test]
fn upstream_helper_parity() {
    let doc: Value =
        serde_json::from_str(include_str!("fixtures/approval_aux.json")).expect("fixture");
    let env = DetectEnv {
        home: doc["env"]["HOME"].as_str().unwrap_or_default().into(),
        hermes_home: doc["env"]["HERMES_HOME"]
            .as_str()
            .unwrap_or_default()
            .into(),
        profile: Some("default".into()),
        ..Default::default()
    };
    let dir = tempfile::tempdir().expect("tmp");
    let mut bad = Vec::new();
    with_env(&env, || {
        for case in doc["cases"].as_array().expect("cases") {
            let c = case["command"].as_str().expect("command");
            let want = &case["result"];
            let got = match case["kind"].as_str().unwrap_or("") {
                "strip" => json!(smart::strip_shell_comments(c)),
                "allowlist_op" => json!(floors::has_allowlist_shell_operator(c)),
                "remote" => json!(detect_remote_writes(c)),
                "content" => json!(detect_content_rule_keys(c)),
                "deny" => {
                    let mut tree = hermes_core::config::defaults().clone();
                    tree["approvals"]["deny"] = case["deny"].clone();
                    let ctx = ToolCtx::new(
                        Arc::new(Config { tree }),
                        dir.path().into(),
                        dir.path().into(),
                    );
                    json!(floors::match_user_deny_rule(&ctx, c))
                }
                other => panic!("unknown kind {other}"),
            };
            if &got != want {
                bad.push(format!(
                    "{} {c:?}\n  want {want}\n  got  {got}",
                    case["kind"]
                ));
            }
        }
    });
    for b in bad.iter().take(20) {
        eprintln!("{b}");
    }
    assert!(
        bad.is_empty(),
        "{} helper verdicts differ from upstream",
        bad.len()
    );
}
