//! CPython `shlex` in POSIX mode with `whitespace_split=True` (the only form the detector uses).

/// Tokenize like `shlex.shlex(s, posix=True, punctuation_chars=punct)` with
/// `whitespace_split=True` and the given `commenters`. shlex's `ValueError`
/// (no closing quotation / no escaped character) as `None`.
pub fn lex(s: &str, punct: &str, commenters: &str) -> Option<Vec<String>> {
    #[derive(PartialEq, Clone, Copy)]
    enum St {
        Ws,
        Word,
        Punct,
        Quote(char),
        Esc(char),
        Eof,
    }
    let chars: Vec<char> = s.chars().collect();
    let mut pos = 0usize;
    let mut pushback: Vec<char> = Vec::new();
    let mut tokens = Vec::new();
    let mut state = St::Ws;
    let is_ws = |c: char| matches!(c, ' ' | '\t' | '\r' | '\n');
    loop {
        let mut token = String::new();
        let mut quoted = false;
        let mut escaped_state = St::Word;
        loop {
            let next: Option<char> = if !punct.is_empty() && !pushback.is_empty() {
                pushback.pop()
            } else if pos < chars.len() {
                pos += 1;
                Some(chars[pos - 1])
            } else {
                None
            };
            match state {
                St::Eof => {
                    token.clear();
                    break;
                }
                St::Ws => match next {
                    None => {
                        state = St::Eof;
                        break;
                    }
                    Some(c) if is_ws(c) => {
                        if !token.is_empty() || quoted {
                            break;
                        }
                    }
                    Some(c) if commenters.contains(c) => {
                        while pos < chars.len() && chars[pos] != '\n' {
                            pos += 1;
                        }
                        pos = (pos + 1).min(chars.len());
                    }
                    Some('\\') => {
                        escaped_state = St::Word;
                        state = St::Esc('\\');
                    }
                    Some(c) if punct.contains(c) => {
                        token.push(c);
                        state = St::Punct;
                    }
                    Some(c) if c == '\'' || c == '"' => state = St::Quote(c),
                    Some(c) => {
                        token.push(c);
                        state = St::Word;
                    }
                },
                St::Quote(q) => {
                    quoted = true;
                    match next {
                        None => return None,
                        Some(c) if c == q => state = St::Word,
                        Some('\\') if q == '"' => {
                            escaped_state = St::Quote(q);
                            state = St::Esc('\\');
                        }
                        Some(c) => token.push(c),
                    }
                }
                St::Esc(e) => {
                    let c = next?;
                    if let St::Quote(q) = escaped_state
                        && c != e
                        && c != q
                    {
                        token.push(e);
                    }
                    token.push(c);
                    state = escaped_state;
                }
                St::Word | St::Punct => match next {
                    None => {
                        state = St::Eof;
                        break;
                    }
                    Some(c) if is_ws(c) => {
                        state = St::Ws;
                        if !token.is_empty() || quoted {
                            break;
                        }
                    }
                    Some(c) if commenters.contains(c) => {
                        while pos < chars.len() && chars[pos] != '\n' {
                            pos += 1;
                        }
                        pos = (pos + 1).min(chars.len());
                        state = St::Ws;
                        if !token.is_empty() || quoted {
                            break;
                        }
                    }
                    Some(c) if state == St::Punct => {
                        if punct.contains(c) {
                            token.push(c);
                        } else {
                            if !is_ws(c) {
                                pushback.push(c);
                            }
                            state = St::Ws;
                            break;
                        }
                    }
                    Some(c) if c == '\'' || c == '"' => state = St::Quote(c),
                    Some('\\') => {
                        escaped_state = St::Word;
                        state = St::Esc('\\');
                    }
                    Some(c) if !punct.contains(c) => token.push(c),
                    Some(c) => {
                        pushback.push(c);
                        state = St::Ws;
                        if !token.is_empty() || quoted {
                            break;
                        }
                    }
                },
            }
        }
        if token.is_empty() && !quoted {
            if state == St::Eof {
                return Some(tokens);
            }
            continue;
        }
        tokens.push(token);
        if state == St::Eof {
            return Some(tokens);
        }
    }
}

/// `shlex.split(s)` (posix, no comments).
pub fn split(s: &str) -> Option<Vec<String>> {
    lex(s, "", "")
}

/// `shlex.quote`.
pub fn quote(s: &str) -> String {
    if s.is_empty() {
        return "''".into();
    }
    let safe = s
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c));
    if safe {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

/// `shlex.join`.
pub fn join<S: AsRef<str>>(args: &[S]) -> String {
    args.iter()
        .map(|a| quote(a.as_ref()))
        .collect::<Vec<_>>()
        .join(" ")
}
