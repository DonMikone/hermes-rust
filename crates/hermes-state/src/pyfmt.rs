//! Byte-exact Python formatting the store shares with upstream: `json.dumps` (default separators,
//! `ensure_ascii`) and the `repr` of the display-identity tuple.

use serde_json::Value;
use std::fmt::Write;

/// `json.dumps(value)` (or `sort_keys=True`) byte-for-byte: `", "`/`": "` separators, `\uXXXX` escapes.
pub fn json_dumps(value: &Value, sort_keys: bool) -> String {
    let mut out = String::new();
    dump(value, sort_keys, &mut out);
    out
}

fn dump(value: &Value, sort_keys: bool, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => match n.as_f64() {
            Some(f) if !(n.is_i64() || n.is_u64()) => float_repr(f, out),
            _ => {
                let _ = write!(out, "{n}");
            }
        },
        Value::String(s) => json_str(s, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                dump(item, sort_keys, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let mut entries: Vec<_> = map.iter().collect();
            if sort_keys {
                entries.sort_by(|a, b| a.0.cmp(b.0));
            }
            for (i, (k, v)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                json_str(k, out);
                out.push_str(": ");
                dump(v, sort_keys, out);
            }
            out.push('}');
        }
    }
}

fn json_str(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            _ => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
        }
    }
    out.push('"');
}

/// Python `float.__repr__`: shortest round-trip digits, scientific outside `1e-4 <= |x| < 1e16`.
pub fn float_repr(f: f64, out: &mut String) {
    if f.is_nan() {
        out.push_str("NaN");
        return;
    }
    if f.is_infinite() {
        out.push_str(if f > 0.0 { "Infinity" } else { "-Infinity" });
        return;
    }
    // `{:e}` is Rust's shortest round-trip form: "-1.5e-5", "1e16".
    let sci = format!("{f:e}");
    let (mantissa, exp) = sci.split_once('e').expect("{:e} has an exponent");
    let exp: i32 = exp.parse().expect("integer exponent");
    let (neg, mantissa) = match mantissa.strip_prefix('-') {
        Some(m) => (true, m),
        None => (false, mantissa),
    };
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let decpt = exp + 1;
    if neg {
        out.push('-');
    }
    if decpt <= -4 || decpt > 16 {
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        let _ = write!(out, "e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs());
    } else if decpt <= 0 {
        out.push_str("0.");
        out.extend(std::iter::repeat_n('0', (-decpt) as usize));
        out.push_str(&digits);
    } else if decpt as usize >= digits.len() {
        out.push_str(&digits);
        out.extend(std::iter::repeat_n('0', decpt as usize - digits.len()));
        out.push_str(".0");
    } else {
        out.push_str(&digits[..decpt as usize]);
        out.push('.');
        out.push_str(&digits[decpt as usize..]);
    }
}

/// One element of a Python tuple whose `repr` is hashed.
pub enum PyVal<'a> {
    None,
    Str(&'a str),
    Int(i64),
    Float(f64),
    Tuple(Vec<PyVal<'a>>),
}

/// `repr(value)` as CPython prints it.
pub fn repr(value: &PyVal, out: &mut String) {
    match value {
        PyVal::None => out.push_str("None"),
        PyVal::Int(i) => {
            let _ = write!(out, "{i}");
        }
        PyVal::Float(f) => float_repr(*f, out),
        PyVal::Str(s) => str_repr(s, out),
        PyVal::Tuple(items) => {
            out.push('(');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                repr(item, out);
            }
            if items.len() == 1 {
                out.push(',');
            }
            out.push(')');
        }
    }
}

fn str_repr(s: &str, out: &mut String) {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if is_printable(c) => out.push(c),
            c if (c as u32) < 0x100 => {
                let _ = write!(out, "\\x{:02x}", c as u32);
            }
            c if (c as u32) < 0x10000 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => {
                let _ = write!(out, "\\U{:08x}", c as u32);
            }
        }
    }
    out.push(quote);
}

/// `str.isprintable` for one char.
// ponytail: covers controls, format chars, separators and private use; unassigned code points (Cn)
// count as printable here. Upgrade path: a generated Unicode category table if a repr ever diverges.
fn is_printable(c: char) -> bool {
    let u = c as u32;
    !matches!(u,
        0x00..=0x1f | 0x7f..=0xa0 | 0xad | 0x600..=0x605 | 0x61c | 0x6dd | 0x70f | 0x890..=0x891
        | 0x8e2 | 0x1680 | 0x180e | 0x2000..=0x200f | 0x2028..=0x202f | 0x205f..=0x2064
        | 0x2066..=0x206f | 0x3000 | 0xd800..=0xf8ff | 0xfeff | 0xfff9..=0xfffb | 0x110bd | 0x110cd
        | 0x13430..=0x1343f | 0x1bca0..=0x1bca3 | 0x1d173..=0x1d17a | 0xe0001 | 0xe0020..=0xe007f
        | 0xf0000..=0x10ffff)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn f(x: f64) -> String {
        let mut s = String::new();
        float_repr(x, &mut s);
        s
    }

    #[test]
    fn float_repr_matches_python() {
        for (x, want) in [
            (1.0, "1.0"),
            (0.1, "0.1"),
            (1796922728.65875, "1796922728.65875"),
            (1e16, "1e+16"),
            (1e15, "1000000000000000.0"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (-2.5e-7, "-2.5e-07"),
            (123456789012345680.0, "1.2345678901234568e+17"),
            (0.0, "0.0"),
        ] {
            assert_eq!(f(x), want, "{x}");
        }
    }

    #[test]
    fn json_dumps_matches_python() {
        let v = json!({"b": [1, 2.5, null, true], "a": "é\u{1F600}\"\n\u{7f}"});
        assert_eq!(
            json_dumps(&v, false),
            r#"{"b": [1, 2.5, null, true], "a": "\u00e9\ud83d\ude00\"\n\u007f"}"#
        );
        assert_eq!(
            json_dumps(&v, true),
            r#"{"a": "\u00e9\ud83d\ude00\"\n\u007f", "b": [1, 2.5, null, true]}"#
        );
    }

    #[test]
    fn repr_matches_python() {
        let mut s = String::new();
        repr(
            &PyVal::Tuple(vec![
                PyVal::Str("it's"),
                PyVal::Str("a\"b'c\\\u{0}\u{a0}é\u{200b}"),
                PyVal::None,
                PyVal::Float(1.5),
                PyVal::Tuple(vec![PyVal::Str("x")]),
            ]),
            &mut s,
        );
        assert_eq!(
            s,
            r#"("it's", 'a"b\'c\\\x00\xa0é\u200b', None, 1.5, ('x',))"#
        );
    }
}
