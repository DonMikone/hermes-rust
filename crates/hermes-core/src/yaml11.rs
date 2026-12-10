//! YAML 1.1 loader with ruamel `safe_load` semantics (`hermes_yaml.py`).
//!
//! Events come from `yaml-rust2` (a YAML 1.2 parser); plain scalars are resolved with the
//! YAML 1.1 rules ruamel applies (`on/off/yes/no/y/n`, `0777` octal, `0x`, `0b`, sexagesimal,
//! `_` separators, `.inf/.nan`), duplicate keys are an error and `<<` merge keys are honoured.
//! Values land in a `serde_json::Value` tree; non-string mapping keys use Python's `str()` form.

use serde_json::{Map, Number, Value};
use std::collections::HashMap;
use std::fmt;
use yaml_rust2::parser::{Event, Parser, Tag};
use yaml_rust2::scanner::{Marker, TScalarStyle};

/// A parse or construction failure, shaped like ruamel's `MarkedYAMLError`.
#[derive(Debug, Clone, PartialEq)]
pub struct YamlError {
    /// 1-based line of the problem, when known.
    pub line: Option<usize>,
    /// 1-based column of the problem, when known.
    pub column: Option<usize>,
    /// Single-line problem text (ruamel's `problem`).
    pub problem: String,
    /// ruamel exception class name (`DuplicateKeyError`, `ParserError`, ...).
    pub kind: &'static str,
}

impl YamlError {
    fn at(kind: &'static str, problem: impl Into<String>, mark: Option<Marker>) -> Self {
        YamlError {
            line: mark.map(|m| m.line()),
            column: mark.map(|m| m.col() + 1),
            problem: problem.into(),
            kind,
        }
    }

    /// `"line 12"` like `config_read_errors._yaml_error_location`, or `""`.
    pub fn location(&self) -> String {
        self.line.map(|l| format!("line {l}")).unwrap_or_default()
    }
}

impl fmt::Display for YamlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.line, self.column) {
            (Some(l), Some(c)) => write!(f, "{} (line {l}, column {c})", self.problem),
            _ => f.write_str(&self.problem),
        }
    }
}

impl std::error::Error for YamlError {}

/// Parse one YAML 1.1 document. An empty stream is `Null`; a leading BOM is ignored.
pub fn parse(src: &str) -> Result<Value, YamlError> {
    let src = src.strip_prefix('\u{feff}').unwrap_or(src);
    let mut parser = Parser::new_from_str(src);
    let mut b = Builder::default();
    let mut docs = 0usize;
    loop {
        let (ev, mark) = parser
            .next_token()
            .map_err(|e| YamlError::at("ParserError", e.info().to_owned(), Some(*e.marker())))?;
        match ev {
            Event::StreamEnd => break,
            Event::DocumentStart => {
                docs += 1;
                if docs > 1 {
                    return Err(YamlError::at(
                        "ComposerError",
                        "but found another document",
                        Some(mark),
                    ));
                }
            }
            ev => b.event(ev, mark)?,
        }
    }
    Ok(b.root.unwrap_or(Value::Null))
}

enum Key {
    Merge,
    Plain(Value, Marker),
}

// A handful of frames live at once; boxing the map variant would only add allocations.
#[allow(clippy::large_enum_variant)]
enum Frame {
    Seq {
        items: Vec<Value>,
        anchor: usize,
    },
    Map {
        map: Map<String, Value>,
        seen: HashMap<String, Value>,
        key: Option<Key>,
        merges: Vec<Value>,
        anchor: usize,
        set: bool,
    },
}

#[derive(Default)]
struct Builder {
    stack: Vec<Frame>,
    anchors: HashMap<usize, Value>,
    root: Option<Value>,
}

impl Builder {
    fn event(&mut self, ev: Event, mark: Marker) -> Result<(), YamlError> {
        match ev {
            Event::Scalar(text, style, anchor, tag) => {
                if style == TScalarStyle::Plain && tag.is_none() && text == "<<" {
                    if let Some(Frame::Map { key: k @ None, .. }) = self.stack.last_mut() {
                        *k = Some(Key::Merge);
                        return Ok(());
                    }
                    return Err(no_constructor("tag:yaml.org,2002:merge", mark));
                }
                let v = scalar(&text, style, tag.as_ref(), mark)?;
                if anchor != 0 {
                    self.anchors.insert(anchor, v.clone());
                }
                self.value(v, mark)
            }
            Event::Alias(id) => {
                let v = self.anchors.get(&id).cloned().ok_or_else(|| {
                    YamlError::at("ComposerError", "found undefined alias", Some(mark))
                })?;
                self.value(v, mark)
            }
            Event::SequenceStart(anchor, tag) => {
                check_collection_tag(tag.as_ref(), "seq", mark)?;
                self.stack.push(Frame::Seq {
                    items: Vec::new(),
                    anchor,
                });
                Ok(())
            }
            Event::MappingStart(anchor, tag) => {
                let set = check_collection_tag(tag.as_ref(), "map", mark)?;
                self.stack.push(Frame::Map {
                    map: Map::new(),
                    seen: HashMap::new(),
                    key: None,
                    merges: Vec::new(),
                    anchor,
                    set,
                });
                Ok(())
            }
            Event::SequenceEnd | Event::MappingEnd => {
                let (v, anchor) = match self.stack.pop() {
                    Some(Frame::Seq { items, anchor, .. }) => (Value::Array(items), anchor),
                    Some(Frame::Map {
                        map,
                        merges,
                        anchor,
                        set,
                        ..
                    }) => (finish_map(map, merges, set), anchor),
                    None => return Ok(()),
                };
                if anchor != 0 {
                    self.anchors.insert(anchor, v.clone());
                }
                self.value(v, mark)
            }
            _ => Ok(()),
        }
    }

    fn value(&mut self, v: Value, mark: Marker) -> Result<(), YamlError> {
        match self.stack.last_mut() {
            None => self.root = Some(v),
            Some(Frame::Seq { items, .. }) => items.push(v),
            Some(Frame::Map {
                map,
                seen,
                key,
                merges,
                ..
            }) => match key.take() {
                None => *key = Some(Key::Plain(v, mark)),
                Some(Key::Merge) => match v {
                    Value::Object(_) => merges.push(v),
                    Value::Array(list) => {
                        for m in list {
                            if !m.is_object() {
                                return Err(YamlError::at(
                                    "ConstructorError",
                                    "expected a mapping for merging, but found sequence item",
                                    Some(mark),
                                ));
                            }
                            merges.push(m);
                        }
                    }
                    _ => {
                        return Err(YamlError::at(
                            "ConstructorError",
                            "expected a mapping or list of mappings for merging",
                            Some(mark),
                        ));
                    }
                },
                Some(Key::Plain(k, kmark)) => {
                    if k.is_object() {
                        return Err(YamlError::at(
                            "ConstructorError",
                            "found unhashable key",
                            Some(kmark),
                        ));
                    }
                    let id = key_identity(&k);
                    if let Some(orig) = seen.get(&id) {
                        return Err(YamlError::at(
                            "DuplicateKeyError",
                            format!(
                                "found duplicate key \"{}\" with value \"{}\" (original value: \"{}\")",
                                py_str(&k),
                                py_str(&v),
                                py_str(orig)
                            ),
                            Some(kmark),
                        ));
                    }
                    seen.insert(id, v.clone());
                    map.insert(py_str(&k), v);
                }
            },
        }
        Ok(())
    }
}

/// Merged keys first (earlier merge sources win), explicit keys override in place.
fn finish_map(explicit: Map<String, Value>, merges: Vec<Value>, set: bool) -> Value {
    let mut out = if merges.is_empty() {
        explicit
    } else {
        let mut out = Map::new();
        for m in merges {
            if let Value::Object(m) = m {
                for (k, v) in m {
                    out.entry(k).or_insert(v);
                }
            }
        }
        for (k, v) in explicit {
            out.insert(k, v);
        }
        out
    };
    if set {
        // ponytail: `!!set` becomes a mapping of nulls (JSON has no set), the shape it is written in.
        out.values_mut().for_each(|v| *v = Value::Null);
    }
    Value::Object(out)
}

fn no_constructor(tag: &str, mark: impl Into<Option<Marker>>) -> YamlError {
    YamlError::at(
        "ConstructorError",
        format!("could not determine a constructor for the tag '{tag}'"),
        mark.into(),
    )
}

fn tag_name(tag: &Tag) -> String {
    if tag.handle.is_empty() {
        tag.suffix.clone()
    } else {
        format!("{}{}", tag.handle, tag.suffix)
    }
}

/// Returns whether the mapping is a `!!set`.
fn check_collection_tag(tag: Option<&Tag>, kind: &str, mark: Marker) -> Result<bool, YamlError> {
    let Some(tag) = tag else { return Ok(false) };
    if tag.handle.is_empty() && tag.suffix == "!" {
        return Ok(false);
    }
    if tag.handle == "tag:yaml.org,2002:" {
        match (tag.suffix.as_str(), kind) {
            ("seq", "seq") | ("map", "map") | ("omap", "seq") | ("pairs", "seq") => {
                return Ok(false);
            }
            ("set", "map") => return Ok(true),
            _ => {}
        }
    }
    Err(no_constructor(&tag_name(tag), mark))
}

fn scalar(
    text: &str,
    style: TScalarStyle,
    tag: Option<&Tag>,
    mark: Marker,
) -> Result<Value, YamlError> {
    let Some(tag) = tag else {
        return if style == TScalarStyle::Plain {
            resolve_plain(text, Some(mark))
        } else {
            Ok(Value::String(text.to_owned()))
        };
    };
    if tag.handle.is_empty() && tag.suffix == "!" {
        return Ok(Value::String(text.to_owned()));
    }
    if tag.handle != "tag:yaml.org,2002:" {
        return Err(no_constructor(&tag_name(tag), mark));
    }
    let bad = |what: &str| {
        YamlError::at(
            "ConstructorError",
            format!("invalid {what} value: '{text}'"),
            Some(mark),
        )
    };
    Ok(match tag.suffix.as_str() {
        "str" => Value::String(text.to_owned()),
        "null" => Value::Null,
        "bool" => match text.to_ascii_lowercase().as_str() {
            "yes" | "y" | "true" | "on" => Value::Bool(true),
            "no" | "n" | "false" | "off" => Value::Bool(false),
            _ => return Err(bad("bool")),
        },
        "int" => construct_int(text.trim()).ok_or_else(|| bad("int"))?,
        "float" => construct_float(text.trim()).ok_or_else(|| bad("float"))?,
        "binary" => {
            let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
            let bytes = base64_decode(&compact).ok_or_else(|| bad("base64"))?;
            // Python keeps bytes; the JSON tree holds them latin-1 decoded (each byte one char).
            Value::String(bytes.into_iter().map(char::from).collect())
        }
        "timestamp" => timestamp(text).ok_or_else(|| bad("timestamp"))?,
        _ => return Err(no_constructor(&tag_name(tag), mark)),
    })
}

fn resolve_plain(s: &str, mark: Option<Marker>) -> Result<Value, YamlError> {
    match s {
        "" | "~" | "null" | "Null" | "NULL" => return Ok(Value::Null),
        "y" | "Y" | "yes" | "Yes" | "YES" | "true" | "True" | "TRUE" | "on" | "On" | "ON" => {
            return Ok(Value::Bool(true));
        }
        "n" | "N" | "no" | "No" | "NO" | "false" | "False" | "FALSE" | "off" | "Off" | "OFF" => {
            return Ok(Value::Bool(false));
        }
        "=" => return Err(no_constructor("tag:yaml.org,2002:value", mark)),
        _ => {}
    }
    let first = s.as_bytes()[0];
    if matches!(first, b'-' | b'+' | b'0'..=b'9' | b'.') {
        if is_float11(s)
            && let Some(v) = construct_float(s)
        {
            return Ok(v);
        }
        if is_int11(s)
            && let Some(v) = construct_int(s)
        {
            return Ok(v);
        }
        if first.is_ascii_digit()
            && let Some(v) = timestamp(s)
        {
            return Ok(v);
        }
    }
    Ok(Value::String(s.to_owned()))
}

fn strip_sign(s: &str) -> (bool, &str) {
    match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    }
}

fn all(s: &str, f: impl Fn(u8) -> bool) -> bool {
    !s.is_empty() && s.bytes().all(f)
}

fn is_digit_us(c: u8) -> bool {
    c.is_ascii_digit() || c == b'_'
}

/// Sexagesimal tail `(?::[0-5]?[0-9])+`.
fn is_sexa_tail(s: &str) -> bool {
    !s.is_empty()
        && s.split(':').skip(1).all(|p| {
            let b = p.as_bytes();
            match b.len() {
                1 => b[0].is_ascii_digit(),
                2 => (b'0'..=b'5').contains(&b[0]) && b[1].is_ascii_digit(),
                _ => false,
            }
        })
        && s.starts_with(':')
}

/// ruamel's YAML 1.1 int resolver regex.
fn is_int11(s: &str) -> bool {
    let (_, u) = strip_sign(s);
    if let Some(b) = u.strip_prefix("0b") {
        return all(b, |c| matches!(c, b'0' | b'1' | b'_'));
    }
    if let Some(h) = u.strip_prefix("0x") {
        return all(h, |c| c.is_ascii_hexdigit() || c == b'_');
    }
    // `0?[0-7_]+`
    if all(u, |c| matches!(c, b'0'..=b'7' | b'_')) {
        return true;
    }
    // `0|[1-9][0-9_]*`
    if u == "0"
        || (u
            .as_bytes()
            .first()
            .is_some_and(|c| (b'1'..=b'9').contains(c))
            && all(u, is_digit_us))
    {
        return true;
    }
    // `[1-9][0-9_]*(?::[0-5]?[0-9])+`
    if let Some(i) = u.find(':') {
        let (head, tail) = u.split_at(i);
        return head
            .as_bytes()
            .first()
            .is_some_and(|c| (b'1'..=b'9').contains(c))
            && all(head, is_digit_us)
            && is_sexa_tail(tail);
    }
    false
}

/// ruamel's YAML 1.1 float resolver regex.
fn split_exp(t: &str) -> (&str, Option<&str>) {
    match t.find(['e', 'E']) {
        Some(i) => (&t[..i], Some(&t[i + 1..])),
        None => (t, None),
    }
}

fn is_float11(s: &str) -> bool {
    let (signed, u) = strip_sign(s);
    let had_sign = signed || s.starts_with('+');
    if matches!(u, ".inf" | ".Inf" | ".INF") {
        return true;
    }
    if matches!(u, ".nan" | ".NaN" | ".NAN") {
        return !had_sign;
    }
    let exp_ok = |e: &str, sign_required: bool| {
        let (has_sign, digits) = match e.as_bytes().first() {
            Some(b'-' | b'+') => (true, &e[1..]),
            _ => (false, e),
        };
        (has_sign || !sign_required) && all(digits, |c| c.is_ascii_digit())
    };
    // `\.[0-9_]+(?:[eE][-+][0-9]+)?` (no sign allowed in 1.1)
    if let Some(rest) = u.strip_prefix('.') {
        let (m, e) = split_exp(rest);
        return !had_sign && all(m, is_digit_us) && e.is_none_or(|e| exp_ok(e, true));
    }
    if !u.as_bytes().first().is_some_and(|c| c.is_ascii_digit()) {
        return false;
    }
    // sexagesimal float `[0-9][0-9_]*(?::[0-5]?[0-9])+\.[0-9_]*`
    if let Some(i) = u.find(':') {
        let (head, tail) = u.split_at(i);
        let Some(dot) = tail.find('.') else {
            return false;
        };
        let (sexa, frac) = tail.split_at(dot);
        return all(head, is_digit_us) && is_sexa_tail(sexa) && frac[1..].bytes().all(is_digit_us);
    }
    let (m, e) = split_exp(u);
    match m.find('.') {
        // `[0-9][0-9_]*\.[0-9_]*(?:[eE][-+]?[0-9]+)?`
        Some(d) => {
            all(&m[..d], is_digit_us)
                && m[d + 1..].bytes().all(is_digit_us)
                && e.is_none_or(|e| exp_ok(e, false))
        }
        // `[0-9][0-9_]*[eE][-+]?[0-9]+`
        None => all(m, is_digit_us) && e.is_some_and(|e| exp_ok(e, false)),
    }
}

fn int_value(neg: bool, mag: u128) -> Value {
    if neg {
        match i64::try_from(mag) {
            Ok(v) => Value::from(-v),
            Err(_) if mag == 1u128 << 63 => Value::from(i64::MIN),
            // ponytail: Python ints are unbounded; beyond i64/u64 we fall back to f64.
            Err(_) => Number::from_f64(-(mag as f64)).map_or(Value::Null, Value::Number),
        }
    } else {
        match u64::try_from(mag) {
            Ok(v) => Value::from(v),
            Err(_) => Number::from_f64(mag as f64).map_or(Value::Null, Value::Number),
        }
    }
}

/// `construct_yaml_int` for YAML 1.1.
fn construct_int(s: &str) -> Option<Value> {
    let cleaned: String = s.chars().filter(|&c| c != '_').collect();
    let (neg, u) = strip_sign(&cleaned);
    if u.is_empty() {
        return None;
    }
    let mag = if u == "0" {
        0
    } else if let Some(b) = u.strip_prefix("0b") {
        u128::from_str_radix(b, 2).ok()?
    } else if let Some(h) = u.strip_prefix("0x") {
        u128::from_str_radix(h, 16).ok()?
    } else if let Some(o) = u.strip_prefix("0o") {
        u128::from_str_radix(o, 8).ok()?
    } else if u.starts_with('0') {
        u128::from_str_radix(u, 8).ok()?
    } else if u.contains(':') {
        let mut v: u128 = 0;
        for part in u.split(':') {
            v = v.checked_mul(60)?.checked_add(part.parse::<u128>().ok()?)?;
        }
        v
    } else {
        u.parse::<u128>().ok()?
    };
    Some(int_value(neg, mag))
}

/// `construct_yaml_float` for YAML 1.1; non-finite values become `"inf"`/`"-inf"`/`"nan"`.
fn construct_float(s: &str) -> Option<Value> {
    let cleaned: String = s
        .chars()
        .filter(|&c| c != '_')
        .collect::<String>()
        .to_ascii_lowercase();
    let (neg, u) = strip_sign(&cleaned);
    let sign = if neg { -1.0 } else { 1.0 };
    // ponytail: JSON cannot hold inf/nan; they are kept as Python's str() so readers see a value.
    if u == ".inf" {
        return Some(Value::String(if neg { "-inf" } else { "inf" }.into()));
    }
    if u == ".nan" {
        return Some(Value::String("nan".into()));
    }
    let v = if u.contains(':') {
        let mut v = 0.0f64;
        for part in u.split(':') {
            v = v * 60.0 + part.parse::<f64>().ok()?;
        }
        v
    } else {
        u.parse::<f64>().ok()?
    };
    Number::from_f64(sign * v).map(Value::Number)
}

/// YAML timestamps: a date stays its text (Python `str(date)`); a datetime becomes `str(datetime)`.
fn timestamp(s: &str) -> Option<Value> {
    let b = s.as_bytes();
    let digits = |r: std::ops::Range<usize>| {
        b.get(r.clone())
            .is_some_and(|x| x.iter().all(u8::is_ascii_digit))
    };
    if b.len() == 10
        && digits(0..4)
        && b[4] == b'-'
        && digits(5..7)
        && b[7] == b'-'
        && digits(8..10)
    {
        return Some(Value::String(s.to_owned()));
    }
    // [0-9]{4}-[0-9]{1,2}-[0-9]{1,2}(T|t|[ \t]+)[0-9]{1,2}:[0-9]{2}:[0-9]{2}(\.[0-9]*)?([ \t]*(Z|[-+][0-9]{1,2}(:[0-9]{2})?))?
    let (date, rest) = s.split_at(s.find(['T', 't', ' ', '\t'])?);
    let mut dp = date.split('-');
    let (y, mo, d) = (dp.next()?, dp.next()?, dp.next()?);
    let num = |p: &str, min: usize, max: usize| {
        (min..=max).contains(&p.len()) && p.bytes().all(|c| c.is_ascii_digit())
    };
    if dp.next().is_some() || !num(y, 4, 4) || !num(mo, 1, 2) || !num(d, 1, 2) {
        return None;
    }
    let rest = rest
        .strip_prefix(['T', 't'])
        .unwrap_or_else(|| rest.trim_start_matches([' ', '\t']));
    let tz_at = rest.find(['Z', '+', '-', ' ', '\t']).unwrap_or(rest.len());
    let (time, tz) = rest.split_at(tz_at);
    let (hms, frac) = match time.find('.') {
        Some(i) => (&time[..i], Some(&time[i + 1..])),
        None => (time, None),
    };
    let mut tp = hms.split(':');
    let (h, mi, se) = (tp.next()?, tp.next()?, tp.next()?);
    if tp.next().is_some() || !num(h, 1, 2) || !num(mi, 2, 2) || !num(se, 2, 2) {
        return None;
    }
    if frac.is_some_and(|f| !f.bytes().all(|c| c.is_ascii_digit())) {
        return None;
    }
    let tz = tz.trim_start_matches([' ', '\t']);
    let tz_s = if tz.is_empty() {
        String::new()
    } else if tz == "Z" {
        "+00:00".into()
    } else {
        let (sign, body) = tz.split_at(1);
        let (th, tm) = body.split_once(':').unwrap_or((body, "00"));
        if !num(th, 1, 2) || !num(tm, 2, 2) {
            return None;
        }
        format!("{sign}{:0>2}:{tm}", th)
    };
    let micros = frac
        .filter(|f| !f.is_empty())
        .map(|f| {
            let f = &f[..f.len().min(6)];
            format!(".{f:0<6}")
        })
        .unwrap_or_default();
    Some(Value::String(format!(
        "{y}-{mo:0>2}-{d:0>2} {h:0>2}:{mi}:{se}{micros}{tz_s}"
    )))
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let s = s.trim_end_matches('=').as_bytes();
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    for chunk in s.chunks(4) {
        let mut acc = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            acc |= val(c)? << (18 - 6 * i);
        }
        let n = match chunk.len() {
            4 => 3,
            3 => 2,
            2 => 1,
            _ => return None,
        };
        out.extend_from_slice(&acc.to_be_bytes()[1..1 + n]);
    }
    Some(out)
}

/// Equality identity of a key under Python semantics (`1 == 1.0 == True`).
fn key_identity(v: &Value) -> String {
    match v {
        Value::Bool(b) => format!("n:{}", u8::from(*b)),
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 9.0e15 => format!("n:{}", f as i64),
            _ => format!("n:{n}"),
        },
        Value::String(s) => format!("s:{s}"),
        Value::Null => "z".into(),
        other => format!("t:{}", py_str(other)),
    }
}

/// Python `str()` of a loaded value (keys, messages).
pub fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

/// Python `repr()` of a loaded value; sequences render as tuples (ruamel's hashable keys).
pub fn py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => match (n.as_i64(), n.as_u64(), n.as_f64()) {
            (Some(i), _, _) => i.to_string(),
            (_, Some(u), _) => u.to_string(),
            (_, _, Some(f)) => py_float(f),
            _ => n.to_string(),
        },
        Value::String(s) => {
            let q = if s.contains('\'') && !s.contains('"') {
                '"'
            } else {
                '\''
            };
            let mut out = String::with_capacity(s.len() + 2);
            out.push(q);
            for c in s.chars() {
                match c {
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if c == q => {
                        out.push('\\');
                        out.push(c);
                    }
                    c => out.push(c),
                }
            }
            out.push(q);
            out
        }
        Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(py_repr).collect();
            if inner.len() == 1 {
                format!("({},)", inner[0])
            } else {
                format!("({})", inner.join(", "))
            }
        }
        Value::Object(m) => {
            let inner: Vec<String> = m
                .iter()
                .map(|(k, v)| format!("{}: {}", py_repr(&Value::String(k.clone())), py_repr(v)))
                .collect();
            format!("{{{}}}", inner.join(", "))
        }
    }
}

/// Python `repr(float)`: shortest round-trip digits, always with a `.0` or exponent.
pub fn py_float(f: f64) -> String {
    if f.is_nan() {
        return "nan".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "inf" } else { "-inf" }.into();
    }
    let abs = f.abs();
    if abs != 0.0 && !(1e-4..1e16).contains(&abs) {
        // Python: 1e+16, 1.5e-05
        let s = format!("{f:e}");
        let (m, e) = s.split_once('e').unwrap_or((&s, "0"));
        let e: i32 = e.parse().unwrap_or(0);
        return format!("{m}e{}{:02}", if e < 0 { '-' } else { '+' }, e.abs());
    }
    let s = f.to_string();
    if s.contains('.') { s } else { format!("{s}.0") }
}

/// Plain spellings YAML 1.1 would not read back as the same string (`on`, `yes`, `null`, `1`,
/// `2024-01-02`, ...): writers must quote them.
pub fn plain_scalar_is_non_string(s: &str) -> bool {
    s == "<<"
        || !matches!(resolve_plain(s, None), Ok(Value::String(r)) if r == s)
        || (s.starts_with(|c: char| c.is_ascii_digit()) && timestamp(s).is_some())
}
