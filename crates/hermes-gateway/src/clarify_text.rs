//! Typed answers to clarify questions (Rust-only): platforms without buttons show all questions of
//! a batch and take one message as the answer to all of them.

/// Splits `text` into one answer per question: one line each, or only numbers in one line. A
/// leading line like "Answers:" does not count. `None` when it does not fit.
pub fn split(text: &str, n: usize) -> Option<Vec<&str>> {
    if n == 1 {
        return Some(vec![text.trim()]);
    }
    let mut lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() > 1 && lines[0].ends_with(':') && lines.len() != n {
        lines.remove(0);
    }
    if lines.len() == n {
        return Some(
            lines
                .iter()
                .enumerate()
                .map(|(i, l)| strip_position(l, i + 1))
                .collect(),
        );
    }
    let [line] = lines[..] else { return None };
    let numbers: Vec<&str> = line
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '/'))
        .filter(|w| !w.is_empty())
        .collect();
    (numbers.len() == n && numbers.iter().all(|w| w.parse::<usize>().is_ok())).then_some(numbers)
}

/// "2. Foo" as the second line answers question 2 with "Foo".
fn strip_position(line: &str, position: usize) -> &str {
    line.strip_prefix(&position.to_string())
        .and_then(|r| r.strip_prefix(['.', ')', ':']))
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .unwrap_or(line)
}

/// The option a number stands for; any other text stays as it is.
pub fn resolve(answer: &str, choices: &[String]) -> String {
    answer
        .trim_end_matches(['.', ')'])
        .parse::<usize>()
        .ok()
        .and_then(|i| choices.get(i.checked_sub(1)?))
        .cloned()
        .unwrap_or_else(|| answer.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_message_answers_every_question() {
        for text in [
            "Antworten:\n1\n2\n1\n1",
            "1\n2\n\n1\n1\n",
            "1 2 1 1",
            "1, 2, 1, 1",
            "1. 1\n2. 2\n3) 1\n4: 1",
        ] {
            assert_eq!(split(text, 4), Some(vec!["1", "2", "1", "1"]), "{text:?}");
        }
        assert_eq!(
            split("Mehr Anfragen\n2", 2),
            Some(vec!["Mehr Anfragen", "2"])
        );
        assert_eq!(split("Ziel:\n2", 2), Some(vec!["Ziel:", "2"]));
        assert_eq!(split(" any\ntext ", 1), Some(vec!["any\ntext"]));
    }

    #[test]
    fn anything_else_does_not_fit() {
        for text in ["", "1 2 3", "macht was ihr wollt bitte", "1\n2\n3"] {
            assert_eq!(split(text, 4), None, "{text:?}");
        }
    }

    #[test]
    fn numbers_become_options() {
        let c = ["A".to_string(), "B".to_string()];
        assert_eq!(resolve("2", &c), "B");
        assert_eq!(resolve("1.", &c), "A");
        assert_eq!(resolve("0", &c), "0");
        assert_eq!(resolve("3", &c), "3");
        assert_eq!(resolve("etwas anderes", &c), "etwas anderes");
        assert_eq!(resolve("1", &[]), "1");
    }
}
