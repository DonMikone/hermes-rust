//! Comment-preserving YAML writes (`utils/files.py::atomic_roundtrip_yaml_save` / `_update`).
//!
//! The document is edited through the lossless `yaml-edit` CST: only nodes whose value changed are
//! replaced, keys missing from the new state are removed, new keys are appended. New values are
//! written by a small block emitter with ruamel's layout (mapping indent 2, sequence indent 4 /
//! offset 2, YAML 1.1-ambiguous words double-quoted). Callers verify the result reads back.

use crate::pyjson::py_float;
use crate::yaml11;
use ::yaml_edit::{AsYaml, Document, Mapping, ScalarValue, Sequence, YamlNode};
use serde_json::{Map, Value};
use std::fmt::Write as _;
use std::str::FromStr;

/// Words ruamel force-double-quotes so YAML 1.1 readers keep them strings (`_YAML11_AMBIGUOUS_WORDS`).
const AMBIGUOUS_WORDS: &[&str] = &[
    "y", "n", "yes", "no", "true", "false", "on", "off", "null", "~",
];

fn needs_double_quotes(s: &str) -> bool {
    s.chars().any(|c| {
        c.is_control() || c == '\u{feff}' || c == '\u{2028}' || c == '\u{2029}' || c == '\u{85}'
    }) || AMBIGUOUS_WORDS.contains(&s.to_lowercase().as_str())
}

fn needs_single_quotes(s: &str) -> bool {
    let first = s.chars().next();
    s.is_empty()
        || yaml11::plain_scalar_is_non_string(s)
        || first.is_some_and(|c| "-?:,[]{}#&*!|>'\"%@`".contains(c) || c.is_whitespace())
        || s.ends_with(char::is_whitespace)
        || s.ends_with(':')
        || s.contains(": ")
        || s.contains(" #")
}

/// A string as a YAML 1.1-safe scalar.
pub fn quote_str(s: &str) -> String {
    if needs_double_quotes(s) {
        let mut out = String::with_capacity(s.len() + 2);
        out.push('"');
        for c in s.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\t' => out.push_str("\\t"),
                '\r' => out.push_str("\\r"),
                c if c.is_control()
                    || matches!(c, '\u{feff}' | '\u{2028}' | '\u{2029}' | '\u{85}') =>
                {
                    let _ = if (c as u32) < 0x100 {
                        write!(out, "\\x{:02x}", c as u32)
                    } else {
                        write!(out, "\\u{:04x}", c as u32)
                    };
                }
                c => out.push(c),
            }
        }
        out.push('"');
        out
    } else if needs_single_quotes(s) {
        format!("'{}'", s.replace('\'', "''"))
    } else {
        s.to_owned()
    }
}

/// A scalar value's YAML text.
pub fn scalar_text(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => if *b { "true" } else { "false" }.into(),
        Value::Number(n) => match (n.as_i64(), n.as_u64(), n.as_f64()) {
            (Some(i), _, _) => i.to_string(),
            (_, Some(u), _) => u.to_string(),
            // ruamel `represent_float`: YAML 1.1 wants a dot in the mantissa (`1.0e+20`)
            (_, _, Some(f)) => {
                let r = py_float(f);
                if r.contains('e') && !r.contains('.') {
                    r.replacen('e', ".0e", 1)
                } else {
                    r
                }
            }
            _ => n.to_string(),
        },
        Value::String(s) => quote_str(s),
        Value::Array(a) if a.is_empty() => "[]".into(),
        Value::Object(m) if m.is_empty() => "{}".into(),
        other => emit(other).trim_end().to_owned(),
    }
}

fn emit_map(out: &mut String, m: &Map<String, Value>, indent: usize, first_inline: bool) {
    for (i, (k, v)) in m.iter().enumerate() {
        if !(first_inline && i == 0) {
            out.push_str(&" ".repeat(indent));
        }
        out.push_str(&quote_str(k));
        out.push(':');
        emit_child(out, v, indent);
    }
}

fn emit_child(out: &mut String, v: &Value, indent: usize) {
    match v {
        Value::Object(m) if !m.is_empty() => {
            out.push('\n');
            emit_map(out, m, indent + 2, false);
        }
        Value::Array(a) if !a.is_empty() => {
            out.push('\n');
            emit_seq(out, a, indent + 2);
        }
        Value::Null => out.push('\n'),
        v => {
            out.push(' ');
            out.push_str(&scalar_text(v));
            out.push('\n');
        }
    }
}

fn emit_seq(out: &mut String, a: &[Value], dash_indent: usize) {
    for item in a {
        out.push_str(&" ".repeat(dash_indent));
        out.push_str("- ");
        match item {
            Value::Object(m) if !m.is_empty() => emit_map(out, m, dash_indent + 2, true),
            Value::Array(inner) if !inner.is_empty() => {
                out.push('\n');
                emit_seq(out, inner, dash_indent + 2);
            }
            v => {
                out.push_str(&scalar_text(v));
                out.push('\n');
            }
        }
    }
}

/// Block YAML for a whole value (`hermes_yaml.safe_dump` layout, insertion order kept).
pub fn emit(v: &Value) -> String {
    let mut out = String::new();
    match v {
        Value::Object(m) if !m.is_empty() => emit_map(&mut out, m, 0, false),
        Value::Array(a) if !a.is_empty() => emit_seq(&mut out, a, 2),
        v => {
            out.push_str(&scalar_text(v));
            out.push('\n');
        }
    }
    out
}

/// Python data equality for writes: `True` vs `1` differ, `1 == 1.0`.
pub fn same_data(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.get(k).is_some_and(|w| same_data(v, w)))
        }
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(v, w)| same_data(v, w))
        }
        (Value::Number(x), Value::Number(y)) => x == y || x.as_f64() == y.as_f64(),
        _ => a == b,
    }
}

/// Hand `f` a CST-ready node for `v`: a typed scalar, or a block collection emitted with the
/// ruamel layout and parsed back.
fn with_node<R>(v: &Value, f: impl FnOnce(&dyn AsYaml) -> R) -> R {
    match v {
        Value::Null => f(&ScalarValue::null()),
        Value::String(s) if needs_double_quotes(s) => f(&ScalarValue::double_quoted(s.as_str())),
        Value::String(s) if needs_single_quotes(s) => f(&ScalarValue::single_quoted(s.as_str())),
        Value::String(s) => f(&ScalarValue::plain(s.as_str())),
        v if !v.is_object() && !v.is_array() => f(&ScalarValue::parse(scalar_text(v))),
        // Collections (empty ones too, as `{}`/`[]`) are emitted, then grafted as CST nodes.
        v => {
            let text = emit(&Value::Object(Map::from_iter([(
                "v".to_owned(),
                v.clone(),
            )])));
            match Document::from_str(&text)
                .ok()
                .and_then(|d| d.as_mapping())
                .and_then(|m| m.get("v"))
            {
                Some(node) => f(&node),
                None => f(&ScalarValue::parse(scalar_text(v))),
            }
        }
    }
}

fn set_node(dst: &Mapping, key: &str, v: &Value) {
    let k = if needs_double_quotes(key) {
        ScalarValue::double_quoted(key)
    } else if needs_single_quotes(key) {
        ScalarValue::single_quoted(key)
    } else {
        ScalarValue::plain(key)
    };
    with_node(v, |n| dst.set(&k, n));
}

/// Element-wise list merge so untouched items keep their comments (`_merge_seq`).
fn merge_seq(dst: &Sequence, old: &[Value], new: &[Value]) {
    for (i, nv) in new.iter().enumerate() {
        let Some(ov) = old.get(i) else {
            with_node(nv, |n| dst.push(n));
            continue;
        };
        if same_data(ov, nv) {
            continue;
        }
        match (ov, nv, dst.get(i)) {
            (Value::Object(om), Value::Object(nm), Some(YamlNode::Mapping(sub)))
                if !om.is_empty() && !nm.is_empty() =>
            {
                merge_map(&sub, om, nm)
            }
            (Value::Array(oa), Value::Array(na), Some(YamlNode::Sequence(sub)))
                if !oa.is_empty() && !na.is_empty() =>
            {
                merge_seq(&sub, oa, na)
            }
            _ => {
                with_node(nv, |n| dst.set(i, n));
            }
        }
    }
    while dst.len() > new.len() {
        dst.remove(dst.len() - 1);
    }
}

/// The JSON-tree key a CST key node loads as (plain `1`/`yes` keys resolve like YAML 1.1).
fn key_name(node: &YamlNode) -> Option<String> {
    let s = node.as_scalar()?;
    let text = s.as_string();
    if s.is_quoted() || !yaml11::plain_scalar_is_non_string(&text) {
        return Some(text);
    }
    match yaml11::parse(&format!("{text}: 0")) {
        Ok(Value::Object(m)) => m.keys().next().cloned(),
        _ => Some(text),
    }
}

fn merge_map(dst: &Mapping, old: &Map<String, Value>, new: &Map<String, Value>) {
    let keys: Vec<(Option<String>, YamlNode)> = dst.keys().map(|k| (key_name(&k), k)).collect();
    for (k, nv) in new {
        let key_node = keys
            .iter()
            .find(|(n, _)| n.as_deref() == Some(k.as_str()))
            .map(|(_, kn)| kn);
        match (
            old.get(k),
            key_node.and_then(|kn| dst.get(kn).map(|node| (kn, node))),
        ) {
            (Some(ov), Some((kn, node))) => match (ov, nv, &node) {
                _ if same_data(ov, nv) => {}
                (Value::Object(om), Value::Object(nm), YamlNode::Mapping(sub))
                    if !om.is_empty() && !nm.is_empty() =>
                {
                    merge_map(sub, om, nm)
                }
                (Value::Array(oa), Value::Array(na), YamlNode::Sequence(sub))
                    if !oa.is_empty() && !na.is_empty() =>
                {
                    merge_seq(sub, oa, na)
                }
                // Write under the key node itself so its spelling/quoting survives.
                _ => with_node(nv, |n| dst.set(kn, n)),
            },
            _ => set_node(dst, k, nv),
        }
    }
    for (name, kn) in &keys {
        if name.as_ref().is_none_or(|n| !new.contains_key(n)) {
            dst.remove(kn);
        }
    }
}

/// Rewrite `src` so it holds `new` while keeping comments, order and quoting of untouched nodes.
/// `None` when the lossless parser cannot round-trip `src` (callers fall back to [`emit`]).
pub fn merge_document(src: &str, new: &Map<String, Value>) -> Option<String> {
    if src.trim().is_empty() {
        return Some(emit(&Value::Object(new.clone())));
    }
    let old = match yaml11::parse(src).ok()? {
        Value::Object(m) => m,
        Value::Null => Map::new(),
        _ => return None,
    };
    let doc = Document::from_str(src).ok()?;
    if doc.to_string() != src {
        return None;
    }
    let Some(root) = doc.as_mapping() else {
        return Some(emit(&Value::Object(new.clone())));
    };
    merge_map(&root, &old, new);
    let mut out = doc.to_string();
    if !out.ends_with('\n') && src.ends_with('\n') {
        out.push('\n');
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn emitter_matches_ruamel_layout_and_reads_back() {
        let v = json!({
            "model": {"default": "x/y", "provider": "on"},
            "list": ["a", {"name": "n", "url": "http://h"}, 1.5, true, null],
            "empty": {}, "s": "a: b", "num": "007", "multi": "a\nb",
        });
        let text = emit(&v);
        assert!(
            text.contains("model:\n  default: x/y\n  provider: \"on\"\n"),
            "{text}"
        );
        assert!(
            text.contains("list:\n  - a\n  - name: \"n\"\n    url: http://h\n  - 1.5\n"),
            "{text}"
        );
        assert!(text.contains("num: '007'"), "{text}");
        assert_eq!(yaml11::parse(&text).unwrap(), v);
    }

    #[test]
    fn merge_keeps_comments_and_only_touches_changed_lines() {
        let src = "# top\nmodel:\n  default: a  # pick\n  provider: x\n\n# tail\nagent:\n  max_turns: 9\n";
        let mut new = match yaml11::parse(src).unwrap() {
            Value::Object(m) => m,
            _ => unreachable!(),
        };
        new["agent"]["max_turns"] = json!(5);
        let out = merge_document(src, &new).unwrap();
        assert_eq!(out, src.replace("max_turns: 9", "max_turns: 5"));
    }

    /// Strings YAML 1.1 would read as something else are quoted, in new keys too (verified against
    /// upstream `hermes_yaml.safe_load` while porting).
    #[test]
    fn ambiguous_scalars_survive_emit_and_merge() {
        let v = json!({
            "n": "007", "date": "2024-01-02", "dt": "2024-01-02 03:04:05", "inf": ".inf", "merge": "<<",
            "eq": "=", "tilde": "~", "sexa": "1:20", "hex": "0x1F", "big": 1e20, "star": "*x", "e": "",
        });
        let text = emit(&v);
        assert_eq!(yaml11::parse(&text).unwrap(), v, "{text}");
        assert!(text.contains("big: 1.0e+20"), "{text}");
        let merged = merge_document("other: 1\n", v.as_object().unwrap()).unwrap();
        assert_eq!(yaml11::parse(&merged).unwrap(), v, "{merged}");
    }

    #[test]
    fn merge_writes_emptied_collections_as_flow_nodes() {
        let src = "model:\n  default: m  # c\nlist:\n  - a\n";
        let new = Map::from_iter([
            ("model".to_owned(), json!({})),
            ("list".to_owned(), json!([])),
        ]);
        let out = merge_document(src, &new).unwrap();
        assert_eq!(yaml11::parse(&out).unwrap(), Value::Object(new), "{out}");
    }

    #[test]
    fn merge_removes_and_appends_keys() {
        let src = "a: 1\nb: 2\n";
        let new = Map::from_iter([
            ("a".to_owned(), json!(1)),
            ("c".to_owned(), json!({"d": "off"})),
        ]);
        let out = merge_document(src, &new).unwrap();
        assert_eq!(yaml11::parse(&out).unwrap(), Value::Object(new));
        assert!(out.starts_with("a: 1\n"), "{out}");
    }
}
