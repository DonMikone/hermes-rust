//! LaTeX macros in prose become the Unicode symbols they name (`telegram_latex.py`), and the code
//! regions those prose passes skip (`rich_code_regions.py`).

use crate::format::py_strip;
use fancy_regex::Regex as FRegex;
use regex::Regex;
use std::collections::HashMap;
use std::sync::LazyLock;

const MACROS: &[(&str, &str)] = &[
    ("to", "→"),
    ("rightarrow", "→"),
    ("leftarrow", "←"),
    ("gets", "←"),
    ("leftrightarrow", "↔"),
    ("Rightarrow", "⇒"),
    ("Leftarrow", "⇐"),
    ("Leftrightarrow", "⇔"),
    ("longrightarrow", "⟶"),
    ("longleftarrow", "⟵"),
    ("Longrightarrow", "⟹"),
    ("Longleftarrow", "⟸"),
    ("implies", "⟹"),
    ("iff", "⟺"),
    ("mapsto", "↦"),
    ("uparrow", "↑"),
    ("downarrow", "↓"),
    ("nearrow", "↗"),
    ("searrow", "↘"),
    ("leq", "≤"),
    ("le", "≤"),
    ("geq", "≥"),
    ("ge", "≥"),
    ("neq", "≠"),
    ("ne", "≠"),
    ("approx", "≈"),
    ("equiv", "≡"),
    ("sim", "∼"),
    ("simeq", "≃"),
    ("cong", "≅"),
    ("propto", "∝"),
    ("ll", "≪"),
    ("gg", "≫"),
    ("perp", "⊥"),
    ("parallel", "∥"),
    ("times", "×"),
    ("div", "÷"),
    ("pm", "±"),
    ("mp", "∓"),
    ("cdot", "·"),
    ("circ", "∘"),
    ("bullet", "•"),
    ("star", "⋆"),
    ("oplus", "⊕"),
    ("otimes", "⊗"),
    ("in", "∈"),
    ("notin", "∉"),
    ("ni", "∋"),
    ("subset", "⊂"),
    ("supset", "⊃"),
    ("subseteq", "⊆"),
    ("supseteq", "⊇"),
    ("cup", "∪"),
    ("cap", "∩"),
    ("forall", "∀"),
    ("exists", "∃"),
    ("nexists", "∄"),
    ("emptyset", "∅"),
    ("varnothing", "∅"),
    ("setminus", "∖"),
    ("land", "∧"),
    ("wedge", "∧"),
    ("lor", "∨"),
    ("vee", "∨"),
    ("neg", "¬"),
    ("lnot", "¬"),
    ("top", "⊤"),
    ("bot", "⊥"),
    ("infty", "∞"),
    ("partial", "∂"),
    ("nabla", "∇"),
    ("sum", "∑"),
    ("prod", "∏"),
    ("int", "∫"),
    ("oint", "∮"),
    ("sqrt", "√"),
    ("alpha", "α"),
    ("beta", "β"),
    ("gamma", "γ"),
    ("delta", "δ"),
    ("epsilon", "ε"),
    ("varepsilon", "ε"),
    ("zeta", "ζ"),
    ("eta", "η"),
    ("theta", "θ"),
    ("vartheta", "ϑ"),
    ("iota", "ι"),
    ("kappa", "κ"),
    ("lambda", "λ"),
    ("mu", "μ"),
    ("nu", "ν"),
    ("xi", "ξ"),
    ("pi", "π"),
    ("rho", "ρ"),
    ("sigma", "σ"),
    ("tau", "τ"),
    ("upsilon", "υ"),
    ("phi", "φ"),
    ("varphi", "φ"),
    ("chi", "χ"),
    ("psi", "ψ"),
    ("omega", "ω"),
    ("Gamma", "Γ"),
    ("Delta", "Δ"),
    ("Theta", "Θ"),
    ("Lambda", "Λ"),
    ("Xi", "Ξ"),
    ("Pi", "Π"),
    ("Sigma", "Σ"),
    ("Upsilon", "Υ"),
    ("Phi", "Φ"),
    ("Psi", "Ψ"),
    ("Omega", "Ω"),
    ("ldots", "…"),
    ("cdots", "⋯"),
    ("dots", "…"),
    ("langle", "⟨"),
    ("rangle", "⟩"),
    ("lceil", "⌈"),
    ("rceil", "⌉"),
    ("lfloor", "⌊"),
    ("rfloor", "⌋"),
    ("angle", "∠"),
    ("hbar", "ℏ"),
    ("ell", "ℓ"),
    ("aleph", "ℵ"),
    ("dagger", "†"),
    ("checkmark", "✓"),
    ("degree", "°"),
];

static MACRO_MAP: LazyLock<HashMap<&'static str, &'static str>> =
    LazyLock::new(|| MACROS.iter().copied().collect());

fn macro_names() -> String {
    let mut names: Vec<&str> = MACROS.iter().map(|m| m.0).collect();
    // Python `sorted(key=len, reverse=True)` is stable: equal lengths keep dict order.
    names.sort_by_key(|n| std::cmp::Reverse(n.len()));
    names.join("|")
}

static MACRO_RE: LazyLock<FRegex> = LazyLock::new(|| {
    let n = macro_names();
    FRegex::new(&format!(
        r"(?<![\w:/\\.~%])((?:\\(?:{n})(?![A-Za-z]))++)(?![A-Za-z-]|\\(?!(?:{n})(?![A-Za-z]))\w)"
    ))
    .unwrap()
});
static RUN_MACRO_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\\([A-Za-z]+)").unwrap());
static MATH_MACRO_RE: LazyLock<FRegex> =
    LazyLock::new(|| FRegex::new(&format!(r"(?<!\\)\\({})(?![A-Za-z])", macro_names())).unwrap());
static INLINE_MATH_RE: LazyLock<FRegex> =
    LazyLock::new(|| FRegex::new(r"(?<![\\$\w])\$([^$\n]{1,120}?)\$(?![\w$])").unwrap());
static AMOUNT_AFTER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[ \t]?\d").unwrap());
static URL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\]\([^()\n]*(?:\([^()\n]*\)[^()\n]*)*\)|\]\([^)\n]*\)|(?:https?|ftp)://[^\s<>]+|www\.[^\s<>]+")
        .unwrap()
});

fn outside_urls(text: &str, transform: impl Fn(&str) -> String) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    for m in URL_RE.find_iter(text) {
        out.push_str(&transform(&text[pos..m.start()]));
        out.push_str(m.as_str());
        pos = m.end();
    }
    out.push_str(&transform(&text[pos..]));
    out
}

fn map_prose_macros(text: &str) -> String {
    MACRO_RE
        .replace_all(text, |c: &fancy_regex::Captures<'_, str>| {
            RUN_MACRO_RE
                .replace_all(&c[1], |mm: &regex::Captures<'_>| {
                    MACRO_MAP[&mm[1]].to_string()
                })
                .into_owned()
        })
        .into_owned()
}

fn inline_math(part: &str) -> String {
    INLINE_MATH_RE
        .replace_all(part, |m: &fancy_regex::Captures<'_, str>| {
            let whole = m.get(0).unwrap();
            let body = &m[1];
            if body.chars().next().is_some_and(char::is_numeric)
                && AMOUNT_AFTER_RE.is_match(&part[whole.end()..])
            {
                return whole.as_str().to_string();
            }
            if !MATH_MACRO_RE.is_match(body).unwrap_or(false) {
                return whole.as_str().to_string();
            }
            let converted = MATH_MACRO_RE
                .replace_all(body, |mm: &fancy_regex::Captures<'_, str>| {
                    MACRO_MAP[&mm[1]].to_string()
                })
                .into_owned();
            if !converted.contains('\\') && !converted.contains('{') {
                py_strip(&converted).to_string()
            } else {
                format!("${converted}$")
            }
        })
        .into_owned()
}

/// Map known LaTeX macros in `prose` (code already excluded by the caller) to Unicode.
pub fn normalize_latex_macros(prose: &str) -> String {
    if !prose.contains('\\') {
        return prose.to_string();
    }
    outside_urls(prose, |part| map_prose_macros(&inline_math(part)))
}

// ---- rich_code_regions.py -------------------------------------------------------------------

const BLOCK_PREFIX: &str = r"[ \t]*(?:(?:>[ \t]*|[-+*][ \t]+|\d+[.)][ \t]+))*";
static FENCE_OPEN_RE: LazyLock<FRegex> = LazyLock::new(|| {
    FRegex::new(&format!(
        r"^{BLOCK_PREFIX}(?P<fence>`{{3,}}(?![^`\n]*`)|~{{3,}})"
    ))
    .unwrap()
});
static LEADIN_FENCE_RE: LazyLock<FRegex> =
    LazyLock::new(|| FRegex::new(r"^(?:(?!```)[^\n])*(?P<fence>`{3,})[^`\s]*[ \t]*\r?$").unwrap());
static FENCE_CLOSE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"^{BLOCK_PREFIX}(?P<fence>`{{3,}}|~{{3,}})[ \t]*\r?$"
    ))
    .unwrap()
});
static LIST_ITEM_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[ \t]*(?:[-+*]|\d+[.)])[ \t]").unwrap());
static INDENTED_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?: {4}| {0,3}\t)").unwrap());
static BACKTICK_RUN_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"`+").unwrap());
static HTML_CODE_OPEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)<(pre|code)\b[^<>\n]*>").unwrap());
static HTML_CODE_CLOSE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)</(pre|code)[ \t]*>").unwrap());
static BLANK_LINE_RE: LazyLock<FRegex> = LazyLock::new(|| FRegex::new(r"\n[ \t]*(?=\n)").unwrap());

fn line_spans(text: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = 0;
    for (i, _) in text.match_indices('\n') {
        out.push((start, i));
        start = i + 1;
    }
    out.push((start, text.len()));
    out
}

fn fence_of_close(line: &str) -> Option<&str> {
    FENCE_CLOSE_RE
        .captures(line)
        .map(|c| c.name("fence").unwrap().as_str())
}

fn block_regions(text: &str) -> Vec<(usize, usize)> {
    let mut regions = Vec::new();
    let mut fence: Option<(u8, usize, usize)> = None;
    let mut indented_start: Option<usize> = None;
    let (mut prev_blank, mut in_list) = (true, false);
    let lines = line_spans(text);
    let mut closer_after: Option<Vec<usize>> = None;
    for (i, &(start, end)) in lines.iter().enumerate() {
        let line = &text[start..end];
        if let Some((ch, width, fstart)) = fence {
            if let Some(f) = fence_of_close(line) {
                if f.as_bytes()[0] == ch && f.len() >= width {
                    regions.push((fstart, end));
                    fence = None;
                    prev_blank = false;
                }
            }
            continue;
        }
        let blank = py_strip(line).is_empty();
        if let Some(s) = indented_start {
            if !blank && !INDENTED_RE.is_match(line) {
                regions.push((s, start - 1));
                indented_start = None;
            }
        }
        let mut opened: Option<(u8, usize, usize)> = FENCE_OPEN_RE
            .captures(line)
            .ok()
            .flatten()
            .map(|c| c.name("fence").unwrap())
            .map(|f| (f.as_str().as_bytes()[0], f.as_str().len(), f.start()));
        if opened.is_none() {
            if let Some(f) = LEADIN_FENCE_RE
                .captures(line)
                .ok()
                .flatten()
                .map(|c| c.name("fence").unwrap())
            {
                let after = closer_after.get_or_insert_with(|| {
                    let mut widest = 0;
                    let mut out = vec![0; lines.len()];
                    for (k, &(s, e)) in lines.iter().enumerate().rev() {
                        out[k] = widest;
                        if let Some(cf) = fence_of_close(&text[s..e]) {
                            if cf.starts_with('`') {
                                widest = widest.max(cf.len());
                            }
                        }
                    }
                    out
                });
                if after[i] >= f.as_str().len() {
                    opened = Some((b'`', f.as_str().len(), f.start()));
                }
            }
        }
        if indented_start.is_none() {
            if let Some((ch, width, off)) = opened {
                fence = Some((ch, width, start + off));
                continue;
            }
        }
        if indented_start.is_none()
            && !blank
            && prev_blank
            && !in_list
            && INDENTED_RE.is_match(line)
        {
            indented_start = Some(start);
        } else if !blank && indented_start.is_none() {
            in_list = LIST_ITEM_RE.is_match(line)
                || (in_list && matches!(line.as_bytes()[0], b' ' | b'\t'));
        }
        prev_blank = blank;
    }
    if let Some((_, _, s)) = fence {
        regions.push((s, text.len()));
    } else if let Some(s) = indented_start {
        regions.push((s, text.len()));
    }
    regions
}

fn inline_regions(text: &str, lo: usize, hi: usize, html: bool, regions: &mut Vec<(usize, usize)>) {
    let slice = &text[lo..hi];
    let runs: Vec<(usize, usize)> = BACKTICK_RUN_RE
        .find_iter(slice)
        .map(|m| (m.start() + lo, m.end() + lo))
        .collect();
    let mut by_width: HashMap<usize, Vec<usize>> = HashMap::new();
    for (k, &(s, e)) in runs.iter().enumerate() {
        by_width.entry(e - s).or_default().push(k);
    }
    let blanks: Vec<usize> = BLANK_LINE_RE
        .find_iter(slice)
        .filter_map(Result::ok)
        .map(|m| m.start() + lo)
        .collect();
    let mut closes: HashMap<String, Vec<usize>> = HashMap::new();
    for c in HTML_CODE_CLOSE_RE.captures_iter(slice) {
        closes
            .entry(c[1].to_lowercase())
            .or_default()
            .push(c.get(0).unwrap().start() + lo);
    }
    let html_tags: Vec<(usize, usize, String)> = if html {
        HTML_CODE_OPEN_RE
            .captures_iter(slice)
            .map(|c| {
                let m = c.get(0).unwrap();
                (m.start() + lo, m.end() + lo, c[1].to_lowercase())
            })
            .collect()
    } else {
        Vec::new()
    };
    let (mut pos, mut k, mut h) = (lo, 0, 0);
    while k < runs.len() || h < html_tags.len() {
        if h < html_tags.len() && (k == runs.len() || html_tags[h].0 < runs[k].0) {
            let (start, open_end, ref name) = html_tags[h];
            h += 1;
            if start < pos {
                continue;
            }
            let ends = closes.get(name).map(Vec::as_slice).unwrap_or_default();
            let j = ends.partition_point(|&e| e < open_end);
            if j < ends.len() {
                let end = text[ends[j]..]
                    .find('>')
                    .map(|i| ends[j] + i + 1)
                    .unwrap_or(text.len());
                regions.push((start, end));
                pos = end;
            }
            continue;
        }
        let (s, e) = runs[k];
        k += 1;
        if s < pos {
            continue;
        }
        let same = &by_width[&(e - s)];
        let j = same.partition_point(|&x| x < k);
        if j == same.len() {
            continue;
        }
        let (close_start, close_end) = runs[same[j]];
        let b = blanks.partition_point(|&x| x < e);
        if b < blanks.len() && blanks[b] < close_start {
            continue;
        }
        regions.push((s, close_end));
        pos = close_end;
        k = same[j] + 1;
    }
}

/// Sorted, disjoint `(start, end)` code spans of `text`.
pub fn rich_code_regions(text: &str, html: bool) -> Vec<(usize, usize)> {
    let mut regions = Vec::new();
    let mut pos = 0;
    let mut blocks = block_regions(text);
    blocks.push((text.len(), text.len()));
    for (start, end) in blocks {
        inline_regions(text, pos, start, html, &mut regions);
        if end > start {
            regions.push((start, end));
        }
        pos = end;
    }
    regions
}

/// `text` with `transform` applied to each stretch between code regions; code verbatim.
pub fn map_outside_code(text: &str, transform: impl Fn(&str) -> String) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    for (start, end) in rich_code_regions(text, true) {
        out.push_str(&transform(&text[pos..start]));
        out.push_str(&text[start..end]);
        pos = end;
    }
    out.push_str(&transform(&text[pos..]));
    out
}
