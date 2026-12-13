//! Byte-exact Python `json.dumps`, `repr()` and `str()` for values Python reads, hashes or shows.

use serde::ser::{Serialize, SerializeMap, Serializer};
use serde_json::Value;
use std::fmt::Write as _;
use std::io;

/// `json.dumps` options. Separators follow Python: `", "`/`": "` by default, `","`/`": "` with an
/// indent, `","`/`":"` when compact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Style {
    /// `ensure_ascii`: escape everything outside `' '..='~'` as `\uXXXX`.
    pub ascii: bool,
    /// `sort_keys`.
    pub sort_keys: bool,
    /// `separators=(",", ":")`.
    pub compact: bool,
    /// `indent=n`.
    pub indent: Option<usize>,
}

impl Style {
    /// `json.dumps(v)`.
    pub const DEFAULT: Style = Style {
        ascii: true,
        sort_keys: false,
        compact: false,
        indent: None,
    };
    /// `json.dumps(v, ensure_ascii=False)`.
    pub const UNICODE: Style = Style {
        ascii: false,
        ..Style::DEFAULT
    };

    /// With `sort_keys=True`.
    pub const fn sorted(self) -> Style {
        Style {
            sort_keys: true,
            ..self
        }
    }

    /// With `separators=(",", ":")`.
    pub const fn compact(self) -> Style {
        Style {
            compact: true,
            ..self
        }
    }

    /// With `indent=n`.
    pub const fn indent(self, n: usize) -> Style {
        Style {
            indent: Some(n),
            ..self
        }
    }
}

/// `json.dumps(v, **style)`.
pub fn dumps(v: &Value, style: Style) -> String {
    if style.sort_keys {
        to_string(&Sorted(v), style)
    } else {
        to_string(v, style)
    }
}

/// `json.dumps` of any serializable value; `style.sort_keys` needs a [`Value`] ([`dumps`]).
pub fn to_string<T: Serialize + ?Sized>(v: &T, style: Style) -> String {
    let mut buf = Vec::with_capacity(128);
    let fmt = PyFormatter {
        style,
        depth: 0,
        has_value: false,
    };
    v.serialize(&mut serde_json::Serializer::with_formatter(&mut buf, fmt))
        .expect("JSON serialization into memory cannot fail");
    String::from_utf8(buf).expect("serde_json writes UTF-8")
}

struct Sorted<'a>(&'a Value);

impl Serialize for Sorted<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Value::Object(m) => {
                let mut entries: Vec<_> = m.iter().collect();
                entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
                let mut map = s.serialize_map(Some(entries.len()))?;
                for (k, v) in entries {
                    map.serialize_entry(k, &Sorted(v))?;
                }
                map.end()
            }
            Value::Array(a) => s.collect_seq(a.iter().map(Sorted)),
            other => other.serialize(s),
        }
    }
}

struct PyFormatter {
    style: Style,
    depth: usize,
    has_value: bool,
}

impl PyFormatter {
    fn item<W: ?Sized + io::Write>(&self, w: &mut W, first: bool) -> io::Result<()> {
        match self.style.indent {
            Some(n) => {
                w.write_all(if first { b"\n" } else { b",\n" })?;
                write!(w, "{:1$}", "", n * self.depth)
            }
            None if first => Ok(()),
            None => w.write_all(if self.style.compact { b"," } else { b", " }),
        }
    }

    fn close<W: ?Sized + io::Write>(&mut self, w: &mut W, bracket: &[u8]) -> io::Result<()> {
        self.depth -= 1;
        if let Some(n) = self.style.indent
            && self.has_value
        {
            write!(w, "\n{:1$}", "", n * self.depth)?;
        }
        self.has_value = true;
        w.write_all(bracket)
    }
}

impl serde_json::ser::Formatter for PyFormatter {
    fn write_f64<W: ?Sized + io::Write>(&mut self, w: &mut W, f: f64) -> io::Result<()> {
        w.write_all(json_float(f).as_bytes())
    }

    fn write_string_fragment<W: ?Sized + io::Write>(
        &mut self,
        w: &mut W,
        fragment: &str,
    ) -> io::Result<()> {
        if !self.style.ascii {
            return w.write_all(fragment.as_bytes());
        }
        let mut start = 0;
        for (i, c) in fragment.char_indices() {
            if c <= '~' {
                continue;
            }
            w.write_all(&fragment.as_bytes()[start..i])?;
            for unit in c.encode_utf16(&mut [0; 2]) {
                write!(w, "\\u{unit:04x}")?;
            }
            start = i + c.len_utf8();
        }
        w.write_all(&fragment.as_bytes()[start..])
    }

    fn begin_array<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.depth += 1;
        self.has_value = false;
        w.write_all(b"[")
    }

    fn end_array<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.close(w, b"]")
    }

    fn begin_array_value<W: ?Sized + io::Write>(
        &mut self,
        w: &mut W,
        first: bool,
    ) -> io::Result<()> {
        self.item(w, first)
    }

    fn end_array_value<W: ?Sized + io::Write>(&mut self, _: &mut W) -> io::Result<()> {
        self.has_value = true;
        Ok(())
    }

    fn begin_object<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.depth += 1;
        self.has_value = false;
        w.write_all(b"{")
    }

    fn end_object<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.close(w, b"}")
    }

    fn begin_object_key<W: ?Sized + io::Write>(
        &mut self,
        w: &mut W,
        first: bool,
    ) -> io::Result<()> {
        self.item(w, first)
    }

    fn begin_object_value<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        w.write_all(if self.style.compact { b":" } else { b": " })
    }

    fn end_object_value<W: ?Sized + io::Write>(&mut self, _: &mut W) -> io::Result<()> {
        self.has_value = true;
        Ok(())
    }
}

/// A float as `json.dumps` writes it (`repr`, with `NaN`/`Infinity`).
fn json_float(f: f64) -> String {
    if f.is_nan() {
        "NaN".into()
    } else if f.is_infinite() {
        if f > 0.0 { "Infinity" } else { "-Infinity" }.into()
    } else {
        py_float(f)
    }
}

/// Python `repr(float)`: shortest round-trip digits, scientific outside `1e-4 <= |x| < 1e16`.
pub fn py_float(f: f64) -> String {
    if f.is_nan() {
        return "nan".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "inf" } else { "-inf" }.into();
    }
    let abs = f.abs();
    if abs != 0.0 && !(1e-4..1e16).contains(&abs) {
        let s = format!("{f:e}");
        let (m, e) = s.split_once('e').unwrap_or((&s, "0"));
        let e: i32 = e.parse().unwrap_or(0);
        return format!("{m}e{}{:02}", if e < 0 { '-' } else { '+' }, e.abs());
    }
    let s = f.to_string();
    if s.contains('.') { s } else { format!("{s}.0") }
}

/// Python `repr()` of a decoded JSON value (`None`, `True`, `'s'`, `[1, 2.0]`, `{'k': 'v'}`).
pub fn py_repr(v: &Value) -> String {
    let mut out = String::new();
    write_repr(v, &mut out);
    out
}

/// [`py_repr`] appended to `out`.
pub fn write_repr(v: &Value, out: &mut String) {
    match v {
        Value::Null => out.push_str("None"),
        Value::Bool(true) => out.push_str("True"),
        Value::Bool(false) => out.push_str("False"),
        Value::Number(n) if n.is_f64() => out.push_str(&py_float(n.as_f64().unwrap_or_default())),
        Value::Number(n) => {
            let _ = write!(out, "{n}");
        }
        Value::String(s) => write_repr_str(s, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_repr(item, out);
            }
            out.push(']');
        }
        Value::Object(m) => {
            out.push('{');
            for (i, (k, item)) in m.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_repr_str(k, out);
                out.push_str(": ");
                write_repr(item, out);
            }
            out.push('}');
        }
    }
}

/// Python `str()` of a decoded JSON value: strings verbatim, everything else [`py_repr`].
pub fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

/// Python `repr(str)`: single quotes unless the text holds `'` and no `"`; non-printables escaped.
pub fn py_repr_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    write_repr_str(s, &mut out);
    out
}

/// [`py_repr_str`] appended to `out`.
pub fn write_repr_str(s: &str, out: &mut String) {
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

/// Python `type(v).__name__` of a decoded JSON value.
pub fn py_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dumps_matches_python() {
        let v = json!({"b": [1, 2.5, null, true, 1e16], "a": "é\u{1F600}\"\n\u{1}\u{7f}"});
        assert_eq!(
            dumps(&v, Style::DEFAULT),
            r#"{"b": [1, 2.5, null, true, 1e+16], "a": "\u00e9\ud83d\ude00\"\n\u0001\u007f"}"#
        );
        assert_eq!(
            dumps(&v, Style::UNICODE),
            "{\"b\": [1, 2.5, null, true, 1e+16], \"a\": \"é\u{1F600}\\\"\\n\\u0001\u{7f}\"}"
        );
        assert_eq!(
            dumps(&v, Style::DEFAULT.sorted().compact()),
            r#"{"a":"\u00e9\ud83d\ude00\"\n\u0001\u007f","b":[1,2.5,null,true,1e+16]}"#
        );
        assert_eq!(
            dumps(
                &json!({"a": [1, {}], "b": [], "c": {"d": 1.0}}),
                Style::DEFAULT.indent(2)
            ),
            "{\n  \"a\": [\n    1,\n    {}\n  ],\n  \"b\": [],\n  \"c\": {\n    \"d\": 1.0\n  }\n}"
        );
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
            (-0.0, "-0.0"),
        ] {
            assert_eq!(py_float(x), want, "{x}");
        }
    }

    #[test]
    fn repr_matches_python() {
        assert_eq!(
            py_repr(&json!(["it's", "a\"b'c\\\u{0}\u{a0}é\u{200b}", null, 1.5, {"k": [true]}])),
            r#"["it's", 'a"b\'c\\\x00\xa0é\u200b', None, 1.5, {'k': [True]}]"#
        );
        assert_eq!(py_str(&json!("x")), "x");
    }
}
