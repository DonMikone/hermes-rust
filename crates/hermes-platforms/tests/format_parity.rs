//! Upstream formatter parity: MarkdownV2 conversion, plain fallback, GFM tables, split + entity
//! carry (fixtures dumped from upstream @ b071c23b by `fixtures/dump_upstream.py`), and the
//! conformance vectors (`tests/conformance/vectors/{telegram,discord}.json`).

use hermes_platforms::format::convert_table_to_bullets;
use hermes_platforms::telegram::chunking::{open_mdv2_entities, split_formatted_mdv2};
use hermes_platforms::telegram::markdown::{strip_mdv2, to_markdown_v2};
use serde_json::Value;

fn fixture(name: &str) -> Value {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn telegram_conformance_vectors() {
    for v in fixture("conformance_telegram.json")["vectors"]
        .as_array()
        .unwrap()
    {
        let input = v["input"].as_str().unwrap();
        assert_eq!(
            to_markdown_v2(input),
            v["native_output"].as_str().unwrap(),
            "vector {}",
            v["id"]
        );
    }
}

#[test]
fn discord_conformance_vectors() {
    // Discord renders markdown natively; `format_message` only rewrites tables.
    for v in fixture("conformance_discord.json")["vectors"]
        .as_array()
        .unwrap()
    {
        let input = v["input"].as_str().unwrap();
        assert_eq!(
            convert_table_to_bullets(input),
            v["native_output"].as_str().unwrap(),
            "vector {}",
            v["id"]
        );
    }
}

#[test]
fn upstream_format_corpus() {
    let fx = fixture("upstream_format.json");
    for c in fx["format"].as_array().unwrap() {
        let input = c["input"].as_str().unwrap();
        assert_eq!(
            to_markdown_v2(input),
            c["mdv2"].as_str().unwrap(),
            "to_markdown_v2({input:?})"
        );
        assert_eq!(
            strip_mdv2(input),
            c["strip"].as_str().unwrap(),
            "_strip_mdv2({input:?})"
        );
        assert_eq!(
            convert_table_to_bullets(input),
            c["tables"].as_str().unwrap(),
            "tables({input:?})"
        );
    }
}

#[test]
fn upstream_split_corpus() {
    let fx = fixture("upstream_format.json");
    for c in fx["splits"].as_array().unwrap() {
        let input = c["input"].as_str().unwrap();
        let want: Vec<String> = serde_json::from_value(c["chunks"].clone()).unwrap();
        let got = split_formatted_mdv2(
            &to_markdown_v2(input),
            4096,
            hermes_gateway::platform::utf16_len,
        );
        assert_eq!(
            got,
            want,
            "split of {:?}…",
            input.chars().take(40).collect::<String>()
        );
    }
    for c in fx["open_entities"].as_array().unwrap() {
        let want: Vec<String> = serde_json::from_value(c["open"].clone()).unwrap();
        assert_eq!(
            open_mdv2_entities(c["input"].as_str().unwrap()),
            want,
            "{}",
            c["input"]
        );
    }
}

#[test]
fn slack_format_matches_upstream() {
    for c in fixture("upstream_format.json")["slack_format"]
        .as_array()
        .unwrap()
    {
        let input = c["input"].as_str().unwrap();
        assert_eq!(
            hermes_platforms::slack::format::format_message(input),
            c["out"].as_str().unwrap(),
            "format_message({input:?})"
        );
    }
}

#[test]
fn slack_blocks_match_upstream() {
    for c in fixture("upstream_format.json")["slack_blocks"]
        .as_array()
        .unwrap()
    {
        let input = c["input"].as_str().unwrap();
        let got = hermes_platforms::slack::blocks::render_blocks(input).map(Value::from);
        assert_eq!(
            got.unwrap_or(Value::Null),
            c["blocks"],
            "render_blocks({input:?})"
        );
    }
}
