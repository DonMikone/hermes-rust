//! Python `json.dumps` byte layout (separators, `ensure_ascii`) for files Python reads and writes.

use serde_json::Value;
use std::fmt::Write;

/// `json.dumps(v)` default: `", "` / `": "`, ASCII-escaped.
pub fn dumps(v: &Value) -> String {
    let mut out = String::new();
    write(&mut out, v, ", ", ": ");
    out
}

/// `json.dumps(v, separators=(",", ":"))`, ASCII-escaped.
pub fn dumps_compact(v: &Value) -> String {
    let mut out = String::new();
    write(&mut out, v, ",", ":");
    out
}

fn write(out: &mut String, v: &Value, item: &str, key: &str) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if let Some(f) = n.as_f64().filter(|_| n.is_f64()) {
                if f.is_finite() && f.fract() == 0.0 && f.abs() < 1e16 {
                    let _ = write!(out, "{f:.1}");
                } else {
                    out.push_str(&n.to_string());
                }
            } else {
                out.push_str(&n.to_string());
            }
        }
        Value::String(s) => write_str(out, s),
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push_str(item);
                }
                write(out, x, item, key);
            }
            out.push(']');
        }
        Value::Object(m) => {
            out.push('{');
            for (i, (k, x)) in m.iter().enumerate() {
                if i > 0 {
                    out.push_str(item);
                }
                write_str(out, k);
                out.push_str(key);
                write(out, x, item, key);
            }
            out.push('}');
        }
    }
}

fn write_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (c as u32) > 0x7f => {
                let mut buf = [0u16; 2];
                for u in c.encode_utf16(&mut buf) {
                    let _ = write!(out, "\\u{u:04x}");
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn matches_python_layout() {
        let v = json!({"pid": 1, "argv": ["hermes", "gateway"], "x": 1.0, "n": null, "s": "é😀"});
        assert_eq!(
            dumps(&v),
            r#"{"pid": 1, "argv": ["hermes", "gateway"], "x": 1.0, "n": null, "s": "\u00e9\ud83d\ude00"}"#
        );
        assert_eq!(dumps_compact(&json!({"a": [1, 2]})), r#"{"a":[1,2]}"#);
    }
}
