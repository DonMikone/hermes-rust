//! YAML 1.1 table test against `fixtures/yaml11_cases.json` (dumped from upstream `hermes_yaml.safe_load`).

use hermes_core::yaml11;
use serde_json::Value;

#[test]
fn yaml11_cases_match_upstream() {
    let cases: Value = serde_json::from_str(include_str!("fixtures/yaml11_cases.json")).unwrap();
    let mut failures = Vec::new();
    for case in cases["cases"].as_array().unwrap() {
        let doc = case["doc"].as_str().unwrap();
        let got = yaml11::parse(doc);
        let ok = match (&got, case.get("error")) {
            (Err(e), Some(kind)) => {
                kind.as_str() == Some(e.kind)
                    || (kind == "DuplicateKeyError" && e.kind == "DuplicateKeyError")
            }
            (Ok(v), None) => {
                let v = if case["group"] == "doc" {
                    v.clone()
                } else {
                    v["v"].clone()
                };
                v == case["value"]
            }
            _ => false,
        };
        if !ok {
            failures.push(format!("{doc:?}: got {got:?}, want {case}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
