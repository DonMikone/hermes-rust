//! Slash-command registry (upstream `hermes_cli/commands.py`), resolution, completion and the
//! CLI dispatcher ([`exec`]).

pub(crate) mod exec;
mod registry;

pub(crate) use exec::{Action, SlashCtx, execute};
pub(crate) use registry::{COMMANDS, RETIRED};

use crate::text::t;

/// Mid-run behaviour (`busy_policy`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Busy {
    Reject,
    Dispatch,
    InterruptThenDispatch,
}

/// One registry entry (`CommandDef`).
#[derive(Debug)]
pub(crate) struct CommandDef {
    pub(crate) name: &'static str,
    pub(crate) description: &'static str,
    pub(crate) category: &'static str,
    pub(crate) aliases: &'static [&'static str],
    pub(crate) args_hint: &'static str,
    /// Explicit `subcommands`, else the `a|b|c` pattern of `args_hint` (`SUBCOMMANDS`).
    pub(crate) subcommands: &'static [&'static str],
    pub(crate) gateway_only: bool,
    pub(crate) busy: Busy,
}

impl CommandDef {
    /// Localized description (`slash.<name>.description`).
    pub(crate) fn describe(&self) -> String {
        let key = format!("slash.{}.description", self.name);
        let v = t(&key, &[]);
        if v == key {
            self.description.to_string()
        } else {
            v
        }
    }
}

/// Commands whose dependencies are out of scope for hermes-rs (PARITY `skipped`/`out`).
/// Each answers [`not_available`] instead of running.
pub(crate) const OUT_OF_SCOPE: &[(&str, &str)] = &[
    ("kanban", "Kanban"),
    ("browser", "browser automation"),
    ("voice", "voice/TTS"),
    ("wake", "voice/TTS"),
    ("login", "Nous Portal OAuth"),
    ("billing", "Nous Portal billing"),
    ("curator", "the skills curator"),
    ("plugins", "the Python plugin system"),
    ("pet", "pets"),
    ("journey", "the learning journey"),
    ("suggestions", "suggestions"),
    ("blueprint", "blueprints"),
    ("moa", "mixture-of-agents"),
    ("update", "self-update"),
    ("worktree", "git worktrees"),
    ("backup", "backups"),
    ("palette", "the command palette"),
    ("handoff", "platform handoff"),
];

/// `normalize_command_name`: no slash, lowercase, `_` spelled `-`.
pub(crate) fn normalize(name: &str) -> String {
    name.trim()
        .trim_start_matches('/')
        .to_lowercase()
        .replace('_', "-")
}

/// `resolve_command`: a name or alias to its definition.
pub(crate) fn resolve(name: &str) -> Option<&'static CommandDef> {
    let n = normalize(name);
    COMMANDS
        .iter()
        .find(|c| c.name == n || c.aliases.contains(&n.as_str()))
}

/// `retired_command`: the replacement invocation of a retired name.
pub(crate) fn retired(name: &str) -> Option<&'static str> {
    let n = normalize(name);
    RETIRED.iter().find(|(o, _)| *o == n).map(|(_, r)| *r)
}

/// `retired_command_notice`.
pub(crate) fn retired_notice(name: &str) -> Option<String> {
    let new = retired(name)?;
    Some(t(
        "commands.retired",
        &[("old", &normalize(name)), ("new", new)],
    ))
}

/// The "not available in hermes-rs" line for an out-of-scope command.
pub(crate) fn not_available(name: &str) -> Option<String> {
    OUT_OF_SCOPE
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(n, why)| format!("/{n} is not available in hermes-rs ({why} is out of scope)."))
}

/// `COMMANDS` keys: `/name` and `/alias` of every non-gateway-only command.
pub(crate) fn cli_command_names() -> Vec<String> {
    COMMANDS
        .iter()
        .filter(|c| !c.gateway_only)
        .flat_map(|c| std::iter::once(c.name).chain(c.aliases.iter().copied()))
        .map(|n| format!("/{n}"))
        .collect()
}

/// `_expand_slash_prefix` matching: unique prefix, else the unique shortest match.
pub(crate) fn expand_prefix(typed: &str, known: &[String]) -> Vec<String> {
    let mut matches: Vec<String> = known
        .iter()
        .filter(|c| c.starts_with(typed))
        .cloned()
        .collect();
    matches.sort();
    matches.dedup();
    if matches.len() > 1 {
        if matches.iter().any(|m| m == typed) {
            return vec![typed.to_string()];
        }
        let min = matches.iter().map(|m| m.chars().count()).min().unwrap_or(0);
        let shortest: Vec<String> = matches
            .iter()
            .filter(|m| m.chars().count() == min)
            .cloned()
            .collect();
        if shortest.len() == 1 {
            return shortest;
        }
    }
    matches
}

/// `unknown_command_lines`: (lead, pointer).
pub(crate) fn unknown_command_lines(typed: &str, known: &[String]) -> (String, String) {
    let base = typed.split_whitespace().next().unwrap_or(typed);
    let close = hermes_core::config::get_close_match(base, known.iter().map(String::as_str), 0.6);
    let hint = close
        .map(|c| {
            format!(
                " {}",
                t("cli.command.did_you_mean_one", &[("suggestion", &c)])
            )
        })
        .unwrap_or_default();
    (
        t(
            "cli.command.unknown_nothing_sent",
            &[("command", base), ("hint", &hint)],
        ),
        t("cli.command.type_help", &[]),
    )
}

/// One completion candidate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Completion {
    /// Replacement text for `line[replace_from..]`.
    pub(crate) text: String,
    pub(crate) display: String,
    pub(crate) meta: String,
    pub(crate) replace_from: usize,
}

/// `SlashCommandCompleter`: command names/aliases (and `skills`) by prefix, then subcommands
/// after the first space.
pub(crate) fn complete(line: &str, skills: &[String]) -> Vec<Completion> {
    let Some(rest) = line.strip_prefix('/') else {
        return Vec::new();
    };
    match rest.split_once(' ') {
        None => {
            let word = rest.to_lowercase();
            let mut out: Vec<Completion> = Vec::new();
            for c in COMMANDS.iter().filter(|c| !c.gateway_only) {
                for n in std::iter::once(c.name).chain(c.aliases.iter().copied()) {
                    if n.starts_with(&word) {
                        let meta = if n == c.name {
                            c.describe()
                        } else {
                            format!("alias for /{}", c.name)
                        };
                        out.push(Completion {
                            text: format!("/{n}"),
                            display: format!("/{n}"),
                            meta,
                            replace_from: 0,
                        });
                    }
                }
            }
            for s in skills {
                if s.starts_with(&word) && !out.iter().any(|c| c.text[1..] == *s) {
                    out.push(Completion {
                        text: format!("/{s}"),
                        display: format!("/{s}"),
                        meta: "skill".into(),
                        replace_from: 0,
                    });
                }
            }
            out
        }
        Some((cmd, args)) => {
            let Some(def) = resolve(cmd) else {
                return Vec::new();
            };
            if args.contains(' ') {
                return Vec::new();
            }
            let from = line.len() - args.len();
            def.subcommands
                .iter()
                .filter(|s| s.starts_with(args) && **s != args)
                .map(|s| Completion {
                    text: s.to_string(),
                    display: s.to_string(),
                    meta: String::new(),
                    replace_from: from,
                })
                .collect()
        }
    }
}

/// `/help` text: categories in registry order, usage suffix and alias lines
/// (`build_commands_by_category`), gateway-only commands excluded.
pub(crate) fn help_text(filter: Option<&str>) -> String {
    let mut cats: Vec<&str> = Vec::new();
    for c in COMMANDS {
        if !c.gateway_only && !cats.contains(&c.category) {
            cats.push(c.category);
        }
    }
    let mut out = String::new();
    for cat in cats {
        let mut lines = Vec::new();
        for c in COMMANDS
            .iter()
            .filter(|c| c.category == cat && !c.gateway_only)
        {
            let desc = if c.args_hint.is_empty() {
                c.describe()
            } else {
                t(
                    "slash.shared.usage_suffix",
                    &[
                        ("description", &c.describe()),
                        ("name", c.name),
                        ("args_hint", c.args_hint),
                    ],
                )
            };
            let mut entries = vec![(format!("/{}", c.name), desc)];
            for a in c.aliases {
                entries.push((
                    format!("/{a}"),
                    t(
                        "slash.shared.alias_for",
                        &[("description", &c.describe()), ("name", c.name)],
                    ),
                ));
            }
            for (n, d) in entries {
                if filter
                    .is_none_or(|f| n.contains(f) || d.to_lowercase().contains(&f.to_lowercase()))
                {
                    lines.push(format!("  {n:<18} {d}"));
                }
            }
        }
        if !lines.is_empty() {
            out.push_str(&format!("{cat}\n{}\n\n", lines.join("\n")));
        }
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Resolution table (`test_commands.py::TestResolveCommand`, `test_slash_dispatch_table.py`).
    #[test]
    fn resolution_table() {
        let cases: &[(&str, Option<&str>)] = &[
            ("new", Some("new")),
            ("/reset", Some("new")),
            ("RESET", Some("new")),
            ("compact", Some("compress")),
            ("bg", Some("bg")),
            ("q", Some("queue")),
            ("s", Some("steer")),
            ("exit", Some("quit")),
            ("v", Some("version")),
            ("ctx", Some("context")),
            ("fork", Some("branch")),
            ("tasks", Some("agents")),
            ("sb", Some("statusbar")),
            ("set_home", None),
            ("sethome", Some("sethome")),
            ("nonexistent", None),
        ];
        for (input, want) in cases {
            assert_eq!(resolve(input).map(|c| c.name), *want, "{input}");
        }
    }

    #[test]
    fn retired_names_answer_a_notice() {
        assert_eq!(retired("set_home"), Some("sethome"));
        assert_eq!(retired("/reload-mcp"), Some("reload mcp"));
        assert_eq!(retired("new"), None);
        // Every retired name is not itself a live command.
        for (old, _) in RETIRED {
            assert!(resolve(old).is_none(), "{old}");
        }
        assert_eq!(
            retired_notice("snap").unwrap(),
            "`/snap` is now `/backup snapshot`."
        );
    }

    #[test]
    fn registry_invariants() {
        let mut seen = std::collections::HashSet::new();
        for c in COMMANDS {
            for n in std::iter::once(c.name).chain(c.aliases.iter().copied()) {
                assert!(seen.insert(n), "duplicate name {n}");
                assert_eq!(normalize(n), n);
            }
        }
        // Pipe patterns in args_hint feed subcommands.
        assert_eq!(
            resolve("approvals").unwrap().subcommands,
            ["manual", "smart", "off"]
        );
    }

    #[test]
    fn prefix_expansion_prefers_unique_shortest() {
        let known: Vec<String> = ["/quit", "/quint-pipeline", "/queue", "/help"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(expand_prefix("/qui", &known), vec!["/quit"]);
        assert_eq!(expand_prefix("/he", &known), vec!["/help"]);
        assert_eq!(expand_prefix("/q", &known), vec!["/quit"]);
        let tie: Vec<String> = vec!["/ab".into(), "/ac".into()];
        assert_eq!(expand_prefix("/a", &tie).len(), 2);
        assert_eq!(expand_prefix("/zzz", &known), Vec::<String>::new());
    }

    #[test]
    fn unknown_command_suggests_close_match() {
        let known = cli_command_names();
        let (lead, pointer) = unknown_command_lines("/modle", &known);
        assert_eq!(
            lead,
            "Unknown command /modle — nothing was sent. Did you mean /model?"
        );
        assert_eq!(pointer, "Type /help for the full list.");
    }

    #[test]
    fn completion_names_aliases_and_subcommands() {
        let c = complete("/res", &[]);
        let texts: Vec<&str> = c.iter().map(|c| c.text.as_str()).collect();
        assert!(
            texts.contains(&"/reset") && texts.contains(&"/resume"),
            "{texts:?}"
        );
        let c = complete("/approvals s", &[]);
        assert_eq!(c.len(), 1);
        assert_eq!((c[0].text.as_str(), c[0].replace_from), ("smart", 11));
        assert!(
            complete("/my", &["my-skill".into()])
                .iter()
                .any(|c| c.meta == "skill")
        );
        // gateway-only commands are not offered in the CLI.
        assert!(complete("/sethom", &[]).is_empty());
        assert!(complete("hello", &[]).is_empty());
    }

    #[test]
    fn help_lists_usage_and_aliases() {
        let h = help_text(None);
        assert!(h.contains("/new"));
        assert!(h.contains("(usage: /new [name])"));
        assert!(h.contains("(alias for /new)"));
        assert!(!h.contains("/sethome"));
    }
}
