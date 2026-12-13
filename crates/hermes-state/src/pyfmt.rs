//! `repr` of the display-identity tuple the store hashes like upstream.

use hermes_core::pyjson::{py_float, write_repr_str};
use std::fmt::Write;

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
        PyVal::Float(f) => out.push_str(&py_float(*f)),
        PyVal::Str(s) => write_repr_str(s, out),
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

#[cfg(test)]
mod tests {
    use super::*;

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
