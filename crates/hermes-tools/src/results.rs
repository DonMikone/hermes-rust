//! Tool-result size limits (`tools/results.py`): head/tail truncation, per-result spill to
//! `<home>/cache/spillover/` with a `<persisted-output>` preview, and the per-turn budget.

use serde_json::{Map, Value};

use crate::registry::Registry;
use crate::spec::ToolCtx;
use hermes_core::pyjson;

pub const DEFAULT_RESULT_SIZE_CHARS: usize = 100_000;
pub const DEFAULT_TURN_BUDGET_CHARS: usize = 200_000;
pub const DEFAULT_PREVIEW_SIZE_CHARS: usize = 1_500;
pub const DEFAULT_MCP_RESULT_SIZE_CHARS: usize = 50_000;
pub const MCP_TOOL_PREFIX: &str = "mcp_";
pub const PERSISTED_OUTPUT_TAG: &str = "<persisted-output>";
pub const PERSISTED_OUTPUT_CLOSING_TAG: &str = "</persisted-output>";
const BUDGET_TOOL_NAME: &str = "__budget_enforcement__";
const CHARS_PER_TOKEN: usize = 4;
const HEAD_RATIO: f64 = 0.4;
const PREVIEW_TAIL_CHARS: usize = 400;
const PREVIEW_MARKER_SLACK: usize = 96;

/// `truncation_notice`.
pub fn truncation_notice(omitted: usize, total: usize, label: &str, unit: &str) -> String {
    format!(
        "\n\n... [{label} TRUNCATED - {} {unit} omitted out of {} total] ...\n\n",
        hermes_core::group_thousands(omitted as u64),
        hermes_core::group_thousands(total as u64)
    )
}

/// `head_tail_split`.
pub fn head_tail_split(budget: usize) -> (usize, usize) {
    let head = (budget as f64 * HEAD_RATIO) as usize;
    (head, budget - head)
}

fn char_slice(s: &str, from: usize, to: usize) -> &str {
    let mut it = s
        .char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(s.len()));
    let start = it.clone().nth(from).unwrap_or(s.len());
    let end = it.nth(to).unwrap_or(s.len());
    &s[start..end.max(start)]
}

/// `truncate_head_tail` (label `OUTPUT`).
pub fn truncate_head_tail(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_owned();
    }
    let (head, tail) = head_tail_split(max_chars);
    let omitted = total - head - tail;
    format!(
        "{}{}{}",
        char_slice(text, 0, head),
        truncation_notice(omitted, total, "OUTPUT", "chars"),
        char_slice(text, total - tail, total)
    )
}

/// Budget constants (`BudgetConfig`).
#[derive(Debug, Clone, PartialEq)]
pub struct BudgetConfig {
    pub default_result_size: usize,
    pub turn_budget: usize,
    pub preview_size: usize,
    pub mcp_result_size: usize,
}

impl Default for BudgetConfig {
    fn default() -> Self {
        BudgetConfig {
            default_result_size: DEFAULT_RESULT_SIZE_CHARS,
            turn_budget: DEFAULT_TURN_BUDGET_CHARS,
            preview_size: DEFAULT_PREVIEW_SIZE_CHARS,
            mcp_result_size: DEFAULT_MCP_RESULT_SIZE_CHARS,
        }
    }
}

impl BudgetConfig {
    /// `resolve_threshold`: pinned (`read_file` = ∞) → `mcp_` prefix → registry per-tool →
    /// default; finite values capped at `default_result_size`.
    pub fn resolve_threshold(&self, reg: &Registry, tool_name: &str) -> f64 {
        if tool_name == "read_file" {
            return f64::INFINITY;
        }
        if tool_name.starts_with(MCP_TOOL_PREFIX) {
            return self.mcp_result_size.min(self.default_result_size) as f64;
        }
        let v = reg.max_result_size(tool_name, self.default_result_size as f64);
        if v.is_infinite() {
            v
        } else {
            v.min(self.default_result_size as f64)
        }
    }
}

fn configured_mcp_result_size(config: &hermes_core::Config) -> usize {
    match config.get("tool_budget.mcp_result_size_chars") {
        Some(Value::Number(n)) => n
            .as_i64()
            .filter(|v| *v > 0)
            .map_or(DEFAULT_MCP_RESULT_SIZE_CHARS, |v| v as usize),
        Some(Value::String(s)) => s
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|v| *v > 0)
            .map_or(DEFAULT_MCP_RESULT_SIZE_CHARS, |v| v as usize),
        _ => DEFAULT_MCP_RESULT_SIZE_CHARS,
    }
}

/// `budget_for_context_window`.
pub fn budget_for_context_window(
    config: &hermes_core::Config,
    context_length: Option<u64>,
) -> BudgetConfig {
    let mcp = configured_mcp_result_size(config);
    let Some(ctx_len) = context_length.filter(|c| *c > 0) else {
        return BudgetConfig {
            mcp_result_size: mcp,
            ..Default::default()
        };
    };
    let window = ctx_len as f64 * CHARS_PER_TOKEN as f64;
    BudgetConfig {
        default_result_size: 8_000usize
            .max(((window * 0.15) as usize).min(DEFAULT_RESULT_SIZE_CHARS)),
        turn_budget: 16_000usize.max(((window * 0.30) as usize).min(DEFAULT_TURN_BUDGET_CHARS)),
        preview_size: DEFAULT_PREVIEW_SIZE_CHARS,
        mcp_result_size: mcp,
    }
}

/// `generate_preview`: cut at the last newline within `max_chars` when it is past halfway.
pub fn generate_preview(content: &str, max_chars: usize) -> (String, bool) {
    if content.chars().count() <= max_chars {
        return (content.to_owned(), false);
    }
    let head = char_slice(content, 0, max_chars);
    let cut = match head.rfind('\n') {
        Some(nl) if head[..nl].chars().count() > max_chars / 2 => &head[..nl + 1],
        _ => head,
    };
    (cut.to_owned(), true)
}

/// A spill file laid out as `lead + text + trail`.
struct Pageable {
    text: String,
    lead: String,
    trail: String,
    command_output: bool,
}

impl Pageable {
    fn whole(content: &str) -> Self {
        Pageable {
            text: content.to_owned(),
            lead: String::new(),
            trail: String::new(),
            command_output: false,
        }
    }
    fn content(&self) -> String {
        format!("{}{}{}", self.lead, self.text, self.trail)
    }
}

/// `sort_keys=True`: keys in code-point order, recursively.
pub(crate) fn sorted(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|k| (k.clone(), sorted(&m[k])))
                    .collect(),
            )
        }
        Value::Array(a) => Value::Array(a.iter().map(sorted).collect()),
        o => o.clone(),
    }
}

fn metadata_block(tag: &str, close: &str, fields: &Map<String, Value>) -> String {
    format!(
        "{tag}\n{}\n{close}",
        pyjson::dumps(
            &sorted(&Value::Object(fields.clone())),
            pyjson::Style::UNICODE.indent(1)
        )
    )
}

/// `_pageable_text`: unwrap the text a JSON tool result carries so `read_file` can page it.
fn pageable_text(content: &str) -> Pageable {
    let Ok(Value::Object(payload)) = serde_json::from_str::<Value>(content) else {
        return Pageable::whole(content);
    };
    if payload.is_empty() {
        return Pageable::whole(content);
    }
    let envelope = payload.contains_key("result")
        && payload
            .keys()
            .all(|k| ["result", "structuredContent", "_meta"].contains(&k.as_str()));
    if !envelope {
        // `_pageable_tool_json`: the longest string field.
        let mut best: Option<(&String, &str)> = None;
        for (k, v) in &payload {
            if let Value::String(s) = v
                && best.is_none_or(|(_, b)| s.chars().count() > b.chars().count())
            {
                best = Some((k, s));
            }
        }
        let Some((key, text)) = best else {
            return Pageable::whole(content);
        };
        if !text.contains('\n')
            || text.contains('\0')
            || (text.chars().count() as f64) < content.chars().count() as f64 / 2.0
        {
            return Pageable::whole(content);
        }
        let (mut header, mut trailer) = (Map::new(), Map::new());
        header.insert("text_field".into(), key.clone().into());
        for (n, v) in &payload {
            if n != key {
                if v.is_object() || v.is_array() {
                    &mut trailer
                } else {
                    &mut header
                }
                .insert(n.clone(), v.clone());
            }
        }
        let trail = if trailer.is_empty() {
            String::new()
        } else {
            format!(
                "\n\n{}\n",
                metadata_block(
                    "<tool-result-metadata>",
                    "</tool-result-metadata>",
                    &trailer
                )
            )
        };
        return Pageable {
            text: text.to_owned(),
            lead: format!(
                "{}\n\n",
                metadata_block("<tool-result-metadata>", "</tool-result-metadata>", &header)
            ),
            trail,
            command_output: payload.contains_key("exit_code"),
        };
    }
    let Some(Value::String(text)) = payload
        .get("result")
        .filter(|v| v.as_str().is_some_and(|s| !s.is_empty()))
    else {
        return Pageable::whole(content);
    };
    let extras: Map<String, Value> = payload
        .iter()
        .filter(|(k, _)| *k != "result")
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let trail = if extras.is_empty() {
        String::new()
    } else {
        format!(
            "\n\n{}\n",
            metadata_block("<mcp-result-metadata>", "</mcp-result-metadata>", &extras)
        )
    };
    Pageable {
        text: text.clone(),
        lead: String::new(),
        trail,
        command_output: false,
    }
}

/// `_head_tail_preview` for command output (results with `exit_code`).
fn head_tail_preview(page: &Pageable, max_chars: usize) -> Option<(String, bool)> {
    if !page.command_output {
        return None;
    }
    let lead_n = page.lead.chars().count();
    let out_n = page.text.chars().count();
    if out_n + lead_n <= max_chars {
        return None;
    }
    let tail_n = out_n.min(PREVIEW_TAIL_CHARS.max(max_chars.saturating_sub(lead_n) / 5));
    let mut tail = char_slice(&page.text, out_n - tail_n, out_n);
    if let Some(nl) = tail[..tail
        .len()
        .saturating_sub(tail.chars().next_back().map_or(0, char::len_utf8))]
        .find('\n')
    {
        tail = &tail[nl + 1..];
    }
    let tail_c = tail.chars().count();
    let head_budget =
        max_chars as isize - lead_n as isize - tail_c as isize - PREVIEW_MARKER_SLACK as isize;
    if head_budget <= 0 || out_n - tail_c <= head_budget as usize {
        return None;
    }
    let mut head = char_slice(&page.text, 0, head_budget as usize);
    if let Some(nl) = head.rfind('\n')
        && head[..nl].chars().count() > head_budget as usize / 2
    {
        head = &head[..nl + 1];
    }
    let hidden = out_n - head.chars().count() - tail_c;
    Some((
        format!(
            "{}{head}\n[... {} chars elided ...]\n{tail}",
            page.lead,
            hermes_core::group_thousands(hidden as u64)
        ),
        true,
    ))
}

/// `_safe_result_filename`.
fn safe_result_filename(id: &str) -> String {
    let raw = if id.is_empty() { "tool_result" } else { id };
    let mut stem: String = String::new();
    let mut prev_bad = false;
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() || "_.-".contains(c) {
            stem.push(c);
            prev_bad = false;
        } else if !prev_bad {
            stem.push('_');
            prev_bad = true;
        }
    }
    let stem_t = stem.trim_matches(['.', '_', '-']).to_owned();
    let changed = stem_t != raw;
    let mut stem = if stem_t.is_empty() {
        "tool_result".to_owned()
    } else {
        stem_t
    };
    if changed || stem.chars().count() > 120 {
        let digest = &hermes_core::sha256_hex(raw.as_bytes())[..12];
        let s: String = stem.chars().take(120).collect();
        let s = s.trim_end_matches(['.', '_', '-']);
        stem = format!("{}_{digest}", if s.is_empty() { "tool_result" } else { s });
    }
    format!("{stem}.txt")
}

/// `_write_to_spillover`: verified host write; None on failure.
// ponytail: no age sweep of cache/spillover here (upstream prunes once per process, keeping
// archives a state.db transcript still references); the gateway housekeeping owns it.
fn write_spillover(home: &std::path::Path, content: &str, filename: &str) -> Option<String> {
    let dir = home.join("cache").join("spillover");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(filename);
    std::fs::write(&path, content.as_bytes()).ok()?;
    let back = std::fs::read(&path).ok()?;
    if back != content.as_bytes() {
        let _ = std::fs::remove_file(&path);
        return None;
    }
    Some(path.to_string_lossy().into_owned())
}

fn persisted_message(preview: &str, has_more: bool, original_size: usize, path: &str) -> String {
    let kb = original_size as f64 / 1024.0;
    let size = if kb >= 1024.0 {
        format!("{:.1} MB", kb / 1024.0)
    } else {
        format!("{kb:.1} KB")
    };
    format!(
        "{PERSISTED_OUTPUT_TAG}\nThis tool result was too large ({} characters, {size}).\nFull output saved to: {path}\nUse the read_file tool with offset and limit to access specific sections of this output.\nRecovery: page through the saved file with read_file (offset/limit) or process it with execute_code — do NOT re-request the same data from the remote API; the archive is kept while this session's transcript references it. If it is missing, inspect the current state before retrying — the call that produced it may already have taken effect.\n\nPreview (first {} chars):\n{preview}{}\n{PERSISTED_OUTPUT_CLOSING_TAG}",
        hermes_core::group_thousands(original_size as u64),
        preview.chars().count(),
        if has_more { "\n..." } else { "" }
    )
}

/// `extract_persisted_path`.
pub fn extract_persisted_path(content: &str) -> Option<&str> {
    if !content.contains(PERSISTED_OUTPUT_TAG) {
        return None;
    }
    content
        .lines()
        .find_map(|l| l.strip_prefix("Full output saved to: "))
        .map(str::trim)
}

/// Layer 2 (`maybe_persist_tool_result`): spill an oversized result, return the preview block.
/// `threshold` overrides the per-tool threshold.
pub fn maybe_persist_tool_result(
    ctx: &ToolCtx,
    reg: &Registry,
    content: String,
    tool_name: &str,
    tool_use_id: &str,
    config: &BudgetConfig,
    threshold: Option<f64>,
) -> String {
    let threshold = threshold.unwrap_or_else(|| config.resolve_threshold(reg, tool_name));
    let n = content.chars().count();
    if threshold.is_infinite() || n as f64 <= threshold {
        return content;
    }
    let page = pageable_text(&content);
    let persisted = page.content();
    let (preview, has_more) = head_tail_preview(&page, config.preview_size)
        .unwrap_or_else(|| generate_preview(&persisted, config.preview_size));
    match write_spillover(&ctx.home, &persisted, &safe_result_filename(tool_use_id)) {
        Some(path) => persisted_message(&preview, has_more, persisted.chars().count(), &path),
        None => format!(
            "{preview}\n\n[Truncated: tool response was {} chars. Full output could not be saved to sandbox.]",
            hermes_core::group_thousands(n as u64)
        ),
    }
}

fn text_size(content: &Value) -> usize {
    match content {
        Value::Array(parts) => parts
            .iter()
            .filter(|p| p.get("type").and_then(Value::as_str) == Some("text"))
            .map(|p| {
                p.get("text")
                    .and_then(Value::as_str)
                    .map_or(0, |t| t.chars().count())
            })
            .sum(),
        Value::String(s) => s.chars().count(),
        _ => 0,
    }
}

/// Layer 3 (`enforce_turn_budget`): persist the largest results of this turn's `role=tool`
/// messages until the aggregate fits `config.turn_budget`. Mutates in place.
pub fn enforce_turn_budget(
    ctx: &ToolCtx,
    reg: &Registry,
    tool_messages: &mut [Value],
    config: &BudgetConfig,
) {
    let sizes: Vec<usize> = tool_messages
        .iter()
        .map(|m| text_size(m.get("content").unwrap_or(&Value::Null)))
        .collect();
    let mut total: isize = sizes.iter().sum::<usize>() as isize;
    if total <= config.turn_budget as isize {
        return;
    }
    let mut cands: Vec<(usize, usize)> = sizes
        .iter()
        .enumerate()
        .filter(|(i, _)| match tool_messages[*i].get("content") {
            Some(Value::Array(_)) => true,
            Some(Value::String(s)) => !s.contains(PERSISTED_OUTPUT_TAG),
            _ => true,
        })
        .map(|(i, s)| (i, *s))
        .collect();
    cands.sort_by_key(|c| std::cmp::Reverse(c.1));
    for (idx, size) in cands {
        if total <= config.turn_budget as isize {
            break;
        }
        let id = tool_messages[idx]
            .get("tool_call_id")
            .and_then(Value::as_str)
            .map_or_else(|| format!("budget_{idx}"), str::to_owned);
        match tool_messages[idx].get("content").cloned() {
            Some(Value::Array(mut parts)) => {
                let best = parts
                    .iter()
                    .enumerate()
                    .filter_map(|(i, p)| {
                        let t = p.get("text").and_then(Value::as_str)?;
                        (p.get("type").and_then(Value::as_str) == Some("text")
                            && !t.contains(PERSISTED_OUTPUT_TAG))
                        .then(|| (i, t.to_owned()))
                    })
                    .max_by_key(|(_, t)| t.chars().count());
                let Some((pi, text)) = best else { continue };
                let rep = maybe_persist_tool_result(
                    ctx,
                    reg,
                    text.clone(),
                    BUDGET_TOOL_NAME,
                    &format!("{id}_part{pi}"),
                    config,
                    Some(0.0),
                );
                if rep != text {
                    total -= text.chars().count() as isize - rep.chars().count() as isize;
                    parts[pi]["text"] = rep.into();
                    tool_messages[idx]["content"] = Value::Array(parts);
                }
            }
            Some(Value::String(s)) => {
                let rep = maybe_persist_tool_result(
                    ctx,
                    reg,
                    s.clone(),
                    BUDGET_TOOL_NAME,
                    &id,
                    config,
                    Some(0.0),
                );
                if rep != s {
                    total += rep.chars().count() as isize - size as isize;
                    tool_messages[idx]["content"] = rep.into();
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    fn ctx(home: &std::path::Path) -> ToolCtx {
        ToolCtx::new(
            Arc::new(hermes_core::Config::default()),
            home.into(),
            home.into(),
        )
    }

    #[test]
    fn head_tail_truncation() {
        let t = "a".repeat(60) + &"b".repeat(40);
        let r = truncate_head_tail(&t, 10);
        assert_eq!(
            r,
            format!(
                "aaaa{}bbbbbb",
                truncation_notice(90, 100, "OUTPUT", "chars")
            )
        );
        assert!(r.contains("[OUTPUT TRUNCATED - 90 chars omitted out of 100 total]"));
        assert_eq!(truncate_head_tail("short", 10), "short");
    }

    #[test]
    fn budget_scales_with_window() {
        let c = hermes_core::Config::default();
        assert_eq!(budget_for_context_window(&c, None), BudgetConfig::default());
        let b = budget_for_context_window(&c, Some(8_000));
        assert_eq!((b.default_result_size, b.turn_budget), (8_000, 16_000));
        let b = budget_for_context_window(&c, Some(65_536));
        assert_eq!((b.default_result_size, b.turn_budget), (39_321, 78_643));
    }

    #[test]
    fn persist_and_threshold() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx(d.path());
        let reg = Registry::new();
        let big = "line\n".repeat(30_000);
        assert_eq!(
            maybe_persist_tool_result(
                &c,
                &reg,
                big.clone(),
                "read_file",
                "x",
                &BudgetConfig::default(),
                None
            ),
            big
        );
        let r = maybe_persist_tool_result(
            &c,
            &reg,
            big.clone(),
            "terminal",
            "call/1",
            &BudgetConfig::default(),
            None,
        );
        assert!(r.starts_with(
            "<persisted-output>\nThis tool result was too large (150,000 characters, 146.5 KB)."
        ));
        let p = extract_persisted_path(&r).unwrap();
        assert!(p.ends_with(".txt") && p.contains("call_1_"));
        assert_eq!(std::fs::read_to_string(p).unwrap(), big);
        assert!(r.ends_with("\n...\n</persisted-output>"));
    }

    #[test]
    fn json_command_output_pages_text() {
        let out = (0..5000)
            .map(|i| format!("row {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let content = pyjson::dumps(
            &json!({"output": out, "exit_code": 1, "error": null}),
            pyjson::Style::UNICODE,
        );
        let p = pageable_text(&content);
        assert!(p.lead.starts_with("<tool-result-metadata>\n{\n \"error\": null,\n \"exit_code\": 1,\n \"text_field\": \"output\"\n}"));
        let (prev, more) = head_tail_preview(&p, 1500).unwrap();
        assert!(more && prev.contains("chars elided ...]\n") && prev.ends_with("row 4999"));
    }

    #[test]
    fn turn_budget_spills_largest() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx(d.path());
        let reg = Registry::new();
        let cfg = BudgetConfig {
            turn_budget: 20_000,
            ..Default::default()
        };
        let mut msgs = vec![
            json!({"role": "tool", "tool_call_id": "a", "content": "x".repeat(15_000)}),
            json!({"role": "tool", "tool_call_id": "b", "content": "y".repeat(10_000)}),
        ];
        enforce_turn_budget(&c, &reg, &mut msgs, &cfg);
        assert!(
            msgs[0]["content"]
                .as_str()
                .unwrap()
                .starts_with(PERSISTED_OUTPUT_TAG)
        );
        assert_eq!(msgs[1]["content"].as_str().unwrap().len(), 10_000);
    }
}
