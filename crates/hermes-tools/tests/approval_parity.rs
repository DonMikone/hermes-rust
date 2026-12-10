//! Every dangerous-command verdict upstream gives for the fixture corpus (Go parity commands plus
//! every command upstream's approval tests feed the detectors), dumped by
//! `tools/fixtures/dump_approval.py` with HOME=/home/user and HERMES_HOME=/home/user/.hermes.

use hermes_tools::approval::detection::{
    DetectEnv, check_sudo_stdin_guard, detect_dangerous_command, detect_hardline_command, with_env,
};
use serde_json::Value;

type Verdict = (
    bool,
    Option<String>,
    bool,
    Option<String>,
    bool,
    Option<String>,
);

#[test]
fn upstream_parity_all_cases() {
    let raw = include_str!("fixtures/approval_parity.json");
    let doc: Value = serde_json::from_str(raw).expect("fixture");
    let cases: Vec<Value> = doc["cases"].as_array().expect("cases").clone();
    assert_eq!(cases.len(), 6263);
    let env = DetectEnv {
        home: doc["env"]["HOME"].as_str().unwrap_or_default().into(),
        hermes_home: doc["env"]["HERMES_HOME"]
            .as_str()
            .unwrap_or_default()
            .into(),
        profile: Some("default".into()),
        ..Default::default()
    };
    let threads = std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .min(8);
    let size = cases.len().div_ceil(threads);
    let handles: Vec<_> = cases
        .chunks(size)
        .map(|chunk| {
            let (chunk, env) = (chunk.to_vec(), env.clone());
            std::thread::Builder::new()
                .stack_size(32 << 20)
                .spawn(move || {
                    with_env(&env, || {
                        let mut bad: Vec<(String, Verdict, Verdict)> = Vec::new();
                        for c in &chunk {
                            let cmd = c["command"].as_str().expect("command");
                            let (h, hd) = detect_hardline_command(cmd);
                            let (d, _, dd) = detect_dangerous_command(cmd);
                            let (s, sd) = check_sudo_stdin_guard(cmd);
                            let s_ = |k: &str| c[k].as_str().map(String::from);
                            let want = (
                                c["hardline"].as_bool().unwrap_or(false),
                                s_("hardline_description"),
                                c["dangerous"].as_bool().unwrap_or(false),
                                s_("description"),
                                c["sudo_stdin_blocked"].as_bool().unwrap_or(false),
                                s_("sudo_stdin_description"),
                            );
                            assert_eq!(
                                c["pattern_key"], c["description"],
                                "pattern key is the description"
                            );
                            let got = (h, hd, d, dd, s, sd);
                            if got != want {
                                bad.push((cmd.to_string(), want, got));
                            }
                        }
                        bad
                    })
                })
                .expect("spawn")
        })
        .collect();
    let bad: Vec<_> = handles
        .into_iter()
        .flat_map(|h| h.join().expect("worker"))
        .collect();
    for (cmd, want, got) in bad.iter().take(20) {
        eprintln!("{cmd:?}\n  want {want:?}\n  got  {got:?}");
    }
    assert!(
        bad.is_empty(),
        "{} of {} verdicts differ from upstream",
        bad.len(),
        cases.len()
    );
}
