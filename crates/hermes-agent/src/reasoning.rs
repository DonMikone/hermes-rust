//! Reasoning extraction and `<think>` stripping on complete texts
//! (`agent_runtime_helpers._strip_think_blocks` / `_extract_reasoning`). Streaming deltas go
//! through `hermes_llm::think::ThinkScrubber`.

use hermes_llm::think::THINK_TAG_NAMES;
use regex::Regex;
use std::sync::LazyLock;

fn alts() -> String {
    THINK_TAG_NAMES
        .iter()
        .map(|t| regex::escape(t))
        .collect::<Vec<_>>()
        .join("|")
}

static CLOSED: LazyLock<Vec<(Regex, Regex)>> = LazyLock::new(|| {
    THINK_TAG_NAMES
        .iter()
        .map(|t| {
            let t = regex::escape(t);
            (
                Regex::new(&format!("(?is)<{t}>.*?</{t}>\\s*")).unwrap(),
                Regex::new(&format!("(?is)<{t}>(.*?)</{t}>")).unwrap(),
            )
        })
        .collect()
});
static UNTERMINATED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!("(?is)(?:^|\\n)[ \\t]*<(?:{})\\b[^>]*>.*$", alts())).unwrap()
});
static ORPHAN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!("(?i)</?(?:{})>\\s*", alts())).unwrap());

/// `_strip_think_blocks`: closed pairs, an unterminated block at a line boundary, orphan tags.
pub fn strip_think_blocks(text: &str) -> String {
    if !text.contains('<') {
        return text.to_string();
    }
    let mut out = text.to_string();
    for (re, _) in CLOSED.iter() {
        out = re.replace_all(&out, "").into_owned();
    }
    out = UNTERMINATED.replace(&out, "").into_owned();
    ORPHAN.replace_all(&out, "").into_owned()
}

/// Inline `<think>…</think>` bodies (`_INLINE_REASONING_PATTERNS`), joined with blank lines.
pub fn inline_reasoning(text: &str) -> Option<String> {
    if !text.contains('<') {
        return None;
    }
    let parts: Vec<String> = CLOSED
        .iter()
        .flat_map(|(_, cap)| cap.captures_iter(text).map(|c| c[1].trim().to_string()))
        .filter(|s| !s.is_empty())
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

/// `_has_content_after_think_block`.
pub fn has_visible_content(text: &str) -> bool {
    !strip_think_blocks(text).trim().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_closed_unterminated_and_orphans() {
        assert_eq!(strip_think_blocks("<think>a</think>\nhello"), "hello");
        assert_eq!(
            strip_think_blocks("done</think> ok"),
            "doneok",
            "orphan tag and its trailing space go"
        );
        assert_eq!(strip_think_blocks("answer\n<think>never closed"), "answer");
        assert_eq!(strip_think_blocks("<THINKING>x</THINKING>hi"), "hi");
        assert_eq!(strip_think_blocks("a < b"), "a < b");
        assert!(!has_visible_content("<think>only</think>  "));
    }

    #[test]
    fn extracts_inline_reasoning() {
        assert_eq!(
            inline_reasoning("<think> plan </think>x<reasoning>why</reasoning>").as_deref(),
            Some("plan\n\nwhy")
        );
        assert_eq!(inline_reasoning("plain"), None);
    }
}
