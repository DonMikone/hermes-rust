//! `fnmatch.fnmatchcase`: `*`, `?`, `[seq]`, `[!seq]`; no escapes, `/` is an ordinary char.

enum Tok {
    Any,
    One,
    Lit(char),
    Class {
        neg: bool,
        ranges: Vec<(char, char)>,
    },
}

fn parse(pat: &str) -> Vec<Tok> {
    let p: Vec<char> = pat.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < p.len() {
        let c = p[i];
        i += 1;
        match c {
            '*' => {
                if !matches!(out.last(), Some(Tok::Any)) {
                    out.push(Tok::Any);
                }
            }
            '?' => out.push(Tok::One),
            '[' => {
                let mut j = i;
                if j < p.len() && p[j] == '!' {
                    j += 1;
                }
                if j < p.len() && p[j] == ']' {
                    j += 1;
                }
                while j < p.len() && p[j] != ']' {
                    j += 1;
                }
                if j >= p.len() {
                    out.push(Tok::Lit('['));
                    continue;
                }
                let mut body = &p[i..j];
                i = j + 1;
                let neg = body.first() == Some(&'!');
                if neg {
                    body = &body[1..];
                }
                let mut ranges = Vec::new();
                let mut k = 0;
                while k < body.len() {
                    if k + 2 < body.len() && body[k + 1] == '-' {
                        if body[k] <= body[k + 2] {
                            ranges.push((body[k], body[k + 2]));
                        }
                        k += 3;
                    } else {
                        ranges.push((body[k], body[k]));
                        k += 1;
                    }
                }
                out.push(Tok::Class { neg, ranges });
            }
            c => out.push(Tok::Lit(c)),
        }
    }
    out
}

fn one(t: &Tok, c: char) -> bool {
    match t {
        Tok::One => true,
        Tok::Lit(l) => *l == c,
        Tok::Class { neg, ranges } => {
            // An empty set never matches (upstream compiles it to `(?!)`), negated or not.
            !ranges.is_empty() && ranges.iter().any(|(a, b)| *a <= c && c <= *b) != *neg
        }
        Tok::Any => true,
    }
}

/// `fnmatch.fnmatchcase(name, pat)`.
pub fn fnmatchcase(name: &str, pat: &str) -> bool {
    let toks = parse(pat);
    let s: Vec<char> = name.chars().collect();
    let (mut ti, mut si) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while si < s.len() {
        if ti < toks.len() {
            if let Tok::Any = toks[ti] {
                star = Some((ti, si));
                ti += 1;
                continue;
            }
            if one(&toks[ti], s[si]) {
                ti += 1;
                si += 1;
                continue;
            }
        }
        match star {
            Some((st, ss)) => {
                ti = st + 1;
                si = ss + 1;
                star = Some((st, ss + 1));
            }
            None => return false,
        }
    }
    while ti < toks.len() && matches!(toks[ti], Tok::Any) {
        ti += 1;
    }
    ti == toks.len()
}

#[cfg(test)]
mod tests {
    use super::fnmatchcase as fnmatch;

    #[test]
    fn fnmatch_matches_python_semantics() {
        assert!(fnmatch("read_issue", "read_*"));
        assert!(!fnmatch("delete_issue", "read_*"));
        assert!(fnmatch("a1", "a[0-9]"));
        assert!(!fnmatch("a1", "a[!0-9]"));
        assert!(fnmatch("crash_now", "crash_*"));
        assert!(fnmatch("x?y", "x[?]y"));
        assert!(!fnmatch("Echo", "echo"));
        assert!(fnmatch("agents.md", "agent*.md"));
        assert!(!fnmatch("ab", "a[!b]"));
    }
}
