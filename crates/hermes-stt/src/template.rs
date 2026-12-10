//! Quote-aware command template rendering (`speech/command_provider.py`).

/// Target shell flavour; upstream switches on `os.name == "nt"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    Posix,
    Cmd,
}

impl Shell {
    pub const fn host() -> Self {
        if cfg!(windows) {
            Shell::Cmd
        } else {
            Shell::Posix
        }
    }
}

/// The quote char active right before byte `position`, or `None` (`shell_quote_context`).
pub fn shell_quote_context(template: &str, position: usize) -> Option<char> {
    let bytes = template.as_bytes();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut i = 0;
    while i < position {
        let c = bytes[i] as char;
        match quote {
            Some('\'') => {
                if c == '\'' {
                    quote = None
                }
            }
            Some(_) => {
                if escaped {
                    escaped = false
                } else if c == '\\' {
                    escaped = true
                } else if c == '"' {
                    quote = None
                }
            }
            None => {
                if c == '\'' || c == '"' {
                    quote = Some(c)
                } else if c == '\\' {
                    i += 1
                }
            }
        }
        i += 1;
    }
    quote
}

const CMD_UNSAFE: &str = "&|^<>%!\"\r\n";

/// Quote one placeholder value for its quote context (`quote_command_placeholder`).
pub fn quote_placeholder(value: &str, ctx: Option<char>, shell: Shell) -> Result<String, String> {
    let windows = shell == Shell::Cmd;
    if windows {
        let mut unsafe_chars: Vec<char> =
            CMD_UNSAFE.chars().filter(|c| value.contains(*c)).collect();
        if !unsafe_chars.is_empty() {
            unsafe_chars.sort_unstable();
            let s: String = unsafe_chars.into_iter().collect();
            return Err(format!(
                "command provider placeholder value contains characters cmd.exe cannot quote safely: {}",
                py_repr(&s)
            ));
        }
    }
    Ok(match ctx {
        Some('\'') => value.replace('\'', r"'\''"),
        Some(_) if windows => {
            let trailing = value.len() - value.trim_end_matches('\\').len();
            format!("{value}{}", "\\".repeat(trailing))
        }
        Some(_) => value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('$', "\\$")
            .replace('`', "\\`"),
        None if windows => list2cmdline(value),
        None => shlex_quote(value),
    })
}

/// Python `repr()` of a short string (quote choice as CPython).
fn py_repr(s: &str) -> String {
    if s.contains('\'') && !s.contains('"') {
        format!("\"{s}\"")
    } else {
        format!(
            "'{}'",
            s.replace('\\', "\\\\")
                .replace('\'', "\\'")
                .replace('\r', "\\r")
                .replace('\n', "\\n")
        )
    }
}

/// `shlex.quote`.
pub fn shlex_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".into();
    }
    if s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&b))
    {
        return s.into();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

/// `subprocess.list2cmdline([s])`.
pub fn list2cmdline(arg: &str) -> String {
    let needquote = arg.is_empty() || arg.contains(' ') || arg.contains('\t');
    let mut out = String::new();
    if needquote {
        out.push('"');
    }
    let mut bs = 0usize;
    for c in arg.chars() {
        match c {
            '\\' => bs += 1,
            '"' => {
                out.push_str(&"\\".repeat(bs * 2));
                bs = 0;
                out.push_str("\\\"");
            }
            _ => {
                out.push_str(&"\\".repeat(bs));
                bs = 0;
                out.push(c);
            }
        }
    }
    out.push_str(&"\\".repeat(bs));
    if needquote {
        out.push_str(&"\\".repeat(bs));
        out.push('"');
    }
    out
}

/// Replace `{name}`/`{{name}}` placeholders quote-aware; other `{{`/`}}` collapse to one brace.
/// `$`-prefixed and (POSIX) backslash-prefixed placeholders stay literal.
pub fn render_command_template(
    template: &str,
    placeholders: &[(&str, &str)],
    shell: Shell,
) -> Result<String, String> {
    let bytes = template.as_bytes();
    let mut out = String::with_capacity(template.len());
    let mut i = 0;
    let mut last = 0;
    while i < bytes.len() {
        if bytes[i] == b'{'
            && !(i > 0
                && (bytes[i - 1] == b'$' || (shell == Shell::Posix && bytes[i - 1] == b'\\')))
        {
            let rest = &template[i..];
            // Python's alternation tries the double form for every name before the single form.
            let hit = placeholders
                .iter()
                .find_map(|(n, v)| {
                    rest.starts_with(&format!("{{{{{n}}}}}"))
                        .then_some((n.len() + 4, *v))
                })
                .or_else(|| {
                    placeholders.iter().find_map(|(n, v)| {
                        rest.starts_with(&format!("{{{n}}}"))
                            .then_some((n.len() + 2, *v))
                    })
                });
            if let Some((len, value)) = hit {
                out.push_str(&collapse(&template[last..i]));
                out.push_str(&quote_placeholder(
                    value,
                    shell_quote_context(template, i),
                    shell,
                )?);
                i += len;
                last = i;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&collapse(&template[last..]));
    Ok(out)
}

fn collapse(s: &str) -> String {
    s.replace("{{", "{").replace("}}", "}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const X: &str = "it's $(rm) `x` \\ \"q\"";

    fn p() -> Vec<(&'static str, &'static str)> {
        vec![
            ("input_path", "/tmp/a b.wav"),
            ("output_path", "/tmp/o.txt"),
            ("language", "de"),
            ("model", ""),
            ("x", X),
        ]
    }

    // Expected strings dumped from upstream render_command_template @ pin.
    #[test]
    fn matches_upstream_rendering_table() {
        let cases: &[(Shell, &str, &str)] = &[
            (
                Shell::Posix,
                "whisper {input_path} -o {output_path} --lang {language} --model {model}",
                "whisper '/tmp/a b.wav' -o /tmp/o.txt --lang de --model ''",
            ),
            (
                Shell::Posix,
                "echo {{\"foo\": {input_path}}}",
                "echo {\"foo\": '/tmp/a b.wav'}",
            ),
            (Shell::Posix, "echo {unknown_name}", "echo {unknown_name}"),
            (
                Shell::Posix,
                "sh -c \"run {x}\"",
                "sh -c \"run it's \\$(rm) \\`x\\` \\\\ \\\"q\\\"\"",
            ),
            (
                Shell::Posix,
                "sh -c 'run {x}'",
                "sh -c 'run it'\\''s $(rm) `x` \\ \"q\"'",
            ),
            (
                Shell::Posix,
                "run {x}",
                "run 'it'\"'\"'s $(rm) `x` \\ \"q\"'",
            ),
            (
                Shell::Posix,
                "run \\{x} ${x} {{x}} {{{x}}}",
                "run \\{x} ${x} 'it'\"'\"'s $(rm) `x` \\ \"q\"' {'it'\"'\"'s $(rm) `x` \\ \"q\"'}",
            ),
            (
                Shell::Cmd,
                "run {input_path} \"{model}\" C:\\v\\{language}.onnx",
                "run \"/tmp/a b.wav\" \"\" C:\\v\\de.onnx",
            ),
            (
                Shell::Cmd,
                "run {model} {output_path}",
                "run \"\" /tmp/o.txt",
            ),
        ];
        for (shell, tpl, want) in cases {
            assert_eq!(
                render_command_template(tpl, &p(), *shell).unwrap(),
                *want,
                "{tpl}"
            );
        }
    }

    #[test]
    fn cmd_refuses_metacharacters() {
        let err = render_command_template("x {x}", &p(), Shell::Cmd).unwrap_err();
        assert_eq!(
            err,
            "command provider placeholder value contains characters cmd.exe cannot quote safely: '\"'"
        );
    }

    #[test]
    fn list2cmdline_backslashes_before_quote() {
        assert_eq!(list2cmdline(r#"a\"b"#), r#"a\\\"b"#);
        assert_eq!(list2cmdline(r"c d\"), r#""c d\\""#);
    }
}
