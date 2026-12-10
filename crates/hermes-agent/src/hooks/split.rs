//! `hermes_cli/_subprocess_compat.py::split_command_line`: `shlex.split` on POSIX; on Windows
//! non-POSIX shlex (backslashes literal) with one layer of matching quotes stripped per token.

/// Split `line` the way upstream does on the current platform.
pub fn split_command_line(line: &str) -> Result<Vec<String>, String> {
    split_command(line, cfg!(windows))
}

/// Split for an explicit platform (`windows = true` is the non-POSIX mode).
pub fn split_command(line: &str, windows: bool) -> Result<Vec<String>, String> {
    if windows {
        split_non_posix(line)
    } else {
        split_posix(line)
    }
}

fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n')
}

fn split_posix(line: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut tok = String::new();
    let (mut in_tok, mut quote, mut escaped) = (false, None::<char>, false);
    for c in line.chars() {
        if escaped {
            if quote == Some('"') && c != '"' && c != '\\' {
                tok.push('\\');
            }
            tok.push(c);
            escaped = false;
        } else if quote == Some('\'') {
            if c == '\'' {
                quote = None;
            } else {
                tok.push(c);
            }
        } else if quote == Some('"') {
            match c {
                '"' => quote = None,
                '\\' => escaped = true,
                _ => tok.push(c),
            }
        } else if c == '\\' {
            escaped = true;
            in_tok = true;
        } else if c == '\'' || c == '"' {
            quote = Some(c);
            in_tok = true;
        } else if is_space(c) {
            if in_tok {
                out.push(std::mem::take(&mut tok));
                in_tok = false;
            }
        } else {
            tok.push(c);
            in_tok = true;
        }
    }
    if escaped {
        return Err("No escaped character".into());
    }
    if quote.is_some() {
        return Err("No closing quotation".into());
    }
    if in_tok {
        out.push(tok);
    }
    Ok(out)
}

fn split_non_posix(line: &str) -> Result<Vec<String>, String> {
    let rs: Vec<char> = line.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < rs.len() {
        if is_space(rs[i]) {
            i += 1;
            continue;
        }
        let start = i;
        let q = rs[i];
        if q == '\'' || q == '"' {
            let end = rs[i + 1..]
                .iter()
                .position(|&c| c == q)
                .map(|p| i + 1 + p)
                .ok_or("No closing quotation")?;
            out.push(rs[start + 1..end].iter().collect());
            i = end + 1;
            continue;
        }
        while i < rs.len() && !is_space(rs[i]) {
            i += 1;
        }
        out.push(rs[start..i].iter().collect());
    }
    Ok(out)
}
