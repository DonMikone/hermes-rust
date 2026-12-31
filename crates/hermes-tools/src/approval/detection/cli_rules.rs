//! `hermes_rs.approvals.cli_rules` (Rust-only): calls of cloud and forge CLIs that need an
//! approval. For `aws`, `gcloud` (with `gsutil`, `bq`) and `hcloud` that is everything that does
//! not clearly only read, for `gh` everything beyond reading and working on issues and pull
//! requests, for `git` deleting on the remote.
//!
//! An approval covers one action of one CLI (`hcloud server create`), never the whole CLI.
//! ponytail: only calls of the CLIs are seen, not the same API over curl or a script; the rights
//! of the token are the hard limit.

use super::budget;
use super::patterns::{
    Capped, deobfuscate, iter_shell_command_starts, shell_command_segment, shell_segment_tokens,
};
use super::pystr::basename;
use super::shell_heredoc::strip_inert_heredoc_bodies;
use super::wrappers::{hardline_detection_variants, wrapper_prefix_end};

const CLIS: [&str; 7] = ["aws", "gcloud", "gsutil", "bq", "hcloud", "gh", "git"];
/// Programs that run the command in their arguments.
const CARRIERS: [&str; 5] = ["xargs", "find", "parallel", "watch", "entr"];

/// What one call needs an approval for: `(approval key, description)`.
type Finding = (String, String);

const CHANGES: &str = "changes something outside this computer or is not known to only read";
const REVEALS: &str = "prints a credential or secret";
const REDIRECTS: &str = "talks to another server or account, or hides what it does";
const UNCLEAR: &str = "cannot be read reliably";

/// Every call in `command` that needs an approval.
pub fn detect_cli_calls(command: &str) -> Vec<Finding> {
    let plain = command.replace(['\'', '"', '\\'], "");
    if !CLIS.iter().any(|c| plain.contains(c)) {
        return Vec::new();
    }
    let mut out: Vec<Finding> = Vec::new();
    // text written to a file is not run; what a shell reads from a heredoc is
    let scanned = strip_inert_heredoc_bodies(command, false);
    let (_, tripped) = budget::with_budget(command, || {
        hardline_detection_variants(&scanned, &mut Capped::off(), &mut |variant| {
            for start in iter_shell_command_starts(&variant) {
                let start = wrapper_prefix_end(&variant, start, None);
                for f in classify_segment(&shell_command_segment(&variant, start)) {
                    if !out.contains(&f) {
                        out.push(f);
                    }
                }
            }
            budget::tripped()
        });
    });
    if tripped {
        out.push(unclear(command));
    }
    out
}

fn finding(key: String, why: &str) -> Finding {
    let description = format!("{key} ({why})");
    (key, description)
}

/// The key is the whole text: approving one unreadable command must not approve the next.
fn unclear(text: &str) -> Finding {
    finding(text.trim().to_string(), UNCLEAR)
}

fn classify_segment(segment: &str) -> Vec<Finding> {
    let Some(mut words) = shell_segment_tokens(segment, 0) else {
        let first = segment.split_whitespace().next().unwrap_or("");
        let known = CLIS.contains(&program(first).as_str());
        return known.then(|| unclear(segment)).into_iter().collect();
    };
    drop_redirections(&mut words);
    let Some(first) = words.first() else {
        return Vec::new();
    };
    let mut at = 0;
    if CARRIERS.contains(&program(first).as_str()) {
        match words
            .iter()
            .position(|w| CLIS.contains(&program(w).as_str()))
        {
            Some(i) => at = i,
            None => return Vec::new(),
        }
    }
    let cli = program(&words[at]);
    let args = &words[at + 1..];
    let call = Call { segment, args };
    match cli.as_str() {
        "aws" => call.aws(),
        "gcloud" => call.gcloud(),
        "hcloud" => call.hcloud(),
        "gsutil" => call.tool("gsutil", &["ls", "cat", "du", "stat", "version", "help"]),
        "bq" => call.tool("bq", &["ls", "show", "head", "version", "help"]),
        "gh" => call.gh(),
        "git" => call.git(),
        _ => Vec::new(),
    }
}

fn program(word: &str) -> String {
    basename(&deobfuscate(word)).to_lowercase()
}

fn drop_redirections(words: &mut Vec<String>) {
    let mut i = 0;
    while i < words.len() {
        if !words[i].is_empty() && words[i].chars().all(|c| c == '<' || c == '>') {
            words.drain(i..(i + 2).min(words.len()));
        } else {
            i += 1;
        }
    }
}

/// How a CLI spells its options.
struct Options {
    /// Take a value in the next word.
    value: &'static [&'static str],
    flag: &'static [&'static str],
    /// Lead to another server or account or hide the call.
    redirect: &'static [&'static str],
}

const AWS: Options = Options {
    value: &[
        "--output",
        "--query",
        "--region",
        "--color",
        "--ca-bundle",
        "--cli-read-timeout",
        "--cli-connect-timeout",
        "--cli-binary-format",
        "--cli-error-format",
        "--endpoint-url",
        "--profile",
    ],
    flag: &[
        "--debug",
        "--no-paginate",
        "--no-sign-request",
        "--no-cli-pager",
        "--no-cli-auto-prompt",
        "--version",
        "--help",
        "--no-verify-ssl",
    ],
    redirect: &["--endpoint-url", "--profile", "--no-verify-ssl"],
};

const GCLOUD: Options = Options {
    value: &[
        "--project",
        "--billing-project",
        "--format",
        "--flatten",
        "--verbosity",
        "--account",
        "--configuration",
        "--flags-file",
        "--access-token-file",
        "--impersonate-service-account",
        "--trace-token",
    ],
    flag: &[
        "--quiet",
        "-q",
        "--help",
        "-h",
        "--version",
        "-v",
        "--user-output-enabled",
        "--no-user-output-enabled",
        "--log-http",
    ],
    redirect: &[
        "--account",
        "--configuration",
        "--flags-file",
        "--access-token-file",
        "--impersonate-service-account",
        "--log-http",
    ],
};

const HCLOUD: Options = Options {
    value: &[
        "--http-timeout",
        "--poll-interval",
        "--config",
        "--context",
        "--debug-file",
        "--endpoint",
        "--hetzner-endpoint",
    ],
    flag: &[
        "--debug",
        "--no-experimental-warnings",
        "--quiet",
        "--help",
        "-h",
    ],
    redirect: &[
        "--config",
        "--context",
        "--debug-file",
        "--endpoint",
        "--hetzner-endpoint",
    ],
};

const GH: Options = Options {
    value: &["-R", "--repo", "--hostname"],
    flag: &["--help", "-h", "--version"],
    redirect: &[],
};

const GIT: Options = Options {
    value: &["-C", "-c", "--git-dir", "--work-tree", "--namespace"],
    flag: &[
        "--no-pager",
        "-P",
        "--paginate",
        "-p",
        "--version",
        "--help",
    ],
    redirect: &[],
};

/// First parts of verbs that change something, in gcloud and hcloud.
const CHANGING: &[&str] = &[
    "create", "delete", "update", "set", "unset", "add", "remove", "enable", "disable", "attach",
    "detach", "change", "reset", "replace", "import", "deploy", "apply", "start", "stop", "resize",
    "restore", "rollback", "patch", "move", "run", "execute", "call", "submit", "cancel", "access",
    "ssh", "connect", "poweron", "poweroff", "reboot", "shutdown", "rebuild", "request", "assign",
    "unassign",
];

struct Call<'a> {
    segment: &'a str,
    args: &'a [String],
}

/// Not known before the command runs.
fn dynamic(word: &str) -> bool {
    word.contains(['$', '`', '*', '{'])
}

fn option_name(arg: &str) -> &str {
    arg.split('=').next().unwrap_or(arg)
}

impl Call<'_> {
    fn words(&self, o: &Options, needed: usize) -> Option<Vec<&str>> {
        self.words_until(o, |words| words.len() >= needed)
    }

    /// The words of the command without options; `None` when an option is unknown, so that it is
    /// unclear which word is which, or a word is only known at run time, before the words so far
    /// are `enough` to judge the command.
    fn words_until(&self, o: &Options, enough: impl Fn(&[&str]) -> bool) -> Option<Vec<&str>> {
        let mut words: Vec<&str> = Vec::new();
        let mut args = self.args.iter().map(String::as_str);
        while let Some(a) = args.next() {
            if !a.starts_with('-') || a == "-" {
                if dynamic(a) && !enough(&words) {
                    return None;
                }
                words.push(a);
                continue;
            }
            let name = option_name(a);
            if o.value.contains(&name) {
                if !a.contains('=') {
                    args.next();
                }
            } else if !o.flag.contains(&name) && !enough(&words) {
                return None;
            }
        }
        Some(words)
    }

    fn has(&self, options: &[&str]) -> bool {
        self.args.iter().any(|a| options.contains(&option_name(a)))
    }

    fn redirects(&self, cli: &str, o: &Options) -> Vec<Finding> {
        o.redirect
            .iter()
            .filter(|r| self.has(&[r]))
            .map(|r| finding(format!("{cli} {r}"), REDIRECTS))
            .collect()
    }

    fn unclear(&self) -> Vec<Finding> {
        vec![unclear(self.segment)]
    }

    /// gcloud, hcloud and gh print the help instead of running anything.
    fn asks_for_help(&self) -> bool {
        self.args.last().is_some_and(|a| a == "--help")
            && !self.args.iter().any(|a| a == "--" || a.contains("ssh"))
    }

    fn aws(&self) -> Vec<Finding> {
        let mut out = self.redirects("aws", &AWS);
        let Some(words) = self.words(&AWS, 2) else {
            return self.unclear();
        };
        let (Some(&service), op) = (words.first(), words.get(1).copied().unwrap_or("")) else {
            return out;
        };
        // `aws help`, `aws s3 help`, `aws s3 cp help`, but no file of that name
        if words.len() <= 3 && words.last() == Some(&"help") {
            return out;
        }
        let key = format!("aws {service} {op}").trim_end().to_string();
        let reads = match (service, op) {
            ("s3", "ls") | ("logs", "tail" | "filter-log-events") => true,
            // a download; --delete would remove local files
            ("s3", "cp" | "sync") => {
                matches!(words[2..], [from, to] if from.starts_with("s3://") && !from.contains('$')
                    && !to.starts_with("s3://") && !dynamic(to))
                    && !self.has(&["--delete"])
            }
            ("s3" | "configure", _) => {
                service == "configure" && matches!(op, "list" | "list-profiles")
            }
            _ => {
                op == "wait"
                    || [
                        "describe-",
                        "list-",
                        "get-",
                        "head-",
                        "batch-get-",
                        "lookup-",
                        "search-",
                    ]
                    .iter()
                    .any(|p| op.starts_with(p))
            }
        };
        if !reads {
            out.push(finding(key, CHANGES));
            return out;
        }
        let secret = (op.starts_with("get-") || op.starts_with("batch-get-"))
            && [
                "token",
                "credential",
                "secret-value",
                "password",
                "access-details",
            ]
            .iter()
            .any(|s| op.contains(s));
        // both also return the environment variables of the function
        let function =
            service == "lambda" && matches!(op, "get-function" | "get-function-configuration");
        if secret || function {
            out.push(finding(key, REVEALS));
        } else if self.has(&["--with-decryption"]) {
            out.push(finding(format!("{key} --with-decryption"), REVEALS));
        }
        out
    }

    /// `<cli> <group>… <verb> <resource>…`: the first word that is a verb decides.
    fn by_verb(
        &self,
        cli: &str,
        o: &Options,
        words: &[&str],
        reads: impl Fn(&str) -> bool,
    ) -> Vec<Finding> {
        let mut out = self.redirects(cli, o);
        if words.is_empty() || matches!(words[0], "help" | "version" | "info" | "topic") {
            return out;
        }
        // the first word is a group, even if it reads like a verb (gcloud run)
        for (i, w) in words.iter().enumerate().skip(1) {
            let changes = CHANGING.iter().any(|c| {
                w.strip_prefix(c)
                    .is_some_and(|r| r.is_empty() || r.starts_with('-'))
            });
            if changes || w.contains("credential") {
                out.push(finding(format!("{cli} {}", words[..=i].join(" ")), CHANGES));
                return out;
            }
            if reads(w) {
                return out;
            }
        }
        // no known verb; the rest may name resources
        let shown = &words[..words.len().min(4)];
        out.push(finding(format!("{cli} {}", shown.join(" ")), CHANGES));
        out
    }

    fn gcloud(&self) -> Vec<Finding> {
        if self.asks_for_help() {
            return Vec::new();
        }
        let reads = |w: &str| {
            matches!(
                w,
                "list" | "describe" | "read" | "tail" | "ls" | "cat" | "du" | "get" | "lookup"
            ) || w.starts_with("list-")
                || w.starts_with("search-")
                || w.starts_with("describe-")
                || w.starts_with("get-")
        };
        let track = |words: &[&str]| {
            usize::from(matches!(
                words.first(),
                Some(&("alpha" | "beta" | "preview"))
            ))
        };
        // after a reading verb (`gcloud projects describe`) nothing changes the verdict
        let enough = |words: &[&str]| {
            words.len() >= 3 || words.iter().skip(track(words) + 1).any(|w| reads(w))
        };
        let Some(words) = self.words_until(&GCLOUD, enough) else {
            return self.unclear();
        };
        self.by_verb("gcloud", &GCLOUD, &words[track(&words)..], reads)
    }

    fn hcloud(&self) -> Vec<Finding> {
        if self.asks_for_help() {
            return Vec::new();
        }
        if self.has(&["--allow-sensitive"]) {
            return vec![finding("hcloud --allow-sensitive".into(), REVEALS)];
        }
        let Some(words) = self.words(&HCLOUD, 2) else {
            return self.unclear();
        };
        match words.first() {
            Some(&"completion") => return Vec::new(),
            Some(&"api") => return vec![finding("hcloud api".into(), CHANGES)],
            _ => {}
        }
        self.by_verb("hcloud", &HCLOUD, &words, |w| {
            matches!(
                w,
                "list" | "describe" | "metrics" | "ip" | "active" | "get" | "folders"
            ) || w.starts_with("list-")
                || w == "export-zonefile"
        })
    }

    fn tool(&self, cli: &str, reads: &[&str]) -> Vec<Finding> {
        // options before the command take values in many ways
        match self.args.iter().find(|a| !a.starts_with('-')) {
            None => Vec::new(),
            Some(verb) if dynamic(verb) => self.unclear(),
            Some(verb) if reads.contains(&verb.as_str()) => Vec::new(),
            Some(verb) => vec![finding(format!("{cli} {verb}"), CHANGES)],
        }
    }

    fn gh(&self) -> Vec<Finding> {
        if self.asks_for_help() {
            return Vec::new();
        }
        let Some(words) = self.words(&GH, 1) else {
            return self.unclear();
        };
        let Some(&group) = words.first() else {
            return Vec::new();
        };
        if group == "api" {
            return self.gh_api(&words);
        }
        let Some(words) = self.words(&GH, 2) else {
            return self.unclear();
        };
        let action = words.get(1).copied().unwrap_or("");
        let free = match group {
            "help" | "version" | "completion" | "status" | "search" | "licenses" | "browse"
            | "ruleset" => true,
            "issue" => !matches!(action, "delete" | "transfer" | "lock" | "unlock"),
            "pr" => match action {
                "merge" | "lock" | "unlock" | "revert" => false,
                "close" => !self.has(&["-d", "--delete-branch"]),
                "review" => !self.has(&["-a", "--approve"]),
                _ => true,
            },
            "repo" => matches!(
                action,
                "list"
                    | "view"
                    | "clone"
                    | "set-default"
                    | "read-dir"
                    | "read-file"
                    | "gitignore"
                    | "license"
            ),
            "release" => matches!(
                action,
                "list" | "view" | "download" | "verify" | "verify-asset"
            ),
            "run" => matches!(action, "list" | "view" | "watch" | "download"),
            "workflow" | "gist" | "cache" | "discussion" => matches!(action, "list" | "view"),
            "label" => matches!(action, "list" | "create" | "edit"),
            "secret" | "org" | "ssh-key" | "gpg-key" | "alias" | "extension" => action == "list",
            "variable" | "config" => matches!(action, "list" | "get"),
            "project" => matches!(action, "list" | "view" | "field-list" | "item-list"),
            "attestation" => matches!(action, "verify" | "download" | "trusted-root"),
            "auth" => action == "status" && !self.has(&["-t", "--show-token"]),
            _ => false,
        };
        if free {
            return Vec::new();
        }
        let why = if group == "auth" { REVEALS } else { CHANGES };
        let key = format!("gh {group} {action}").trim_end().to_string();
        vec![finding(key, why)]
    }

    /// GET is free. A field turns the call into a POST, unless the method is given.
    fn gh_api(&self, words: &[&str]) -> Vec<Finding> {
        let mut method = "";
        let mut fields: Vec<&str> = Vec::new();
        let mut body = false;
        let mut args = self.args.iter().map(String::as_str).peekable();
        while let Some(a) = args.next() {
            let (name, value) = match a.split_once('=') {
                Some((n, v)) if a.starts_with("--") => (n, Some(v)),
                _ if a.starts_with('-') && !a.starts_with("--") && a.len() > 2 => {
                    (&a[..a.char_indices().nth(2).map_or(a.len(), |(i, _)| i)], {
                        let rest = a.char_indices().nth(2).map_or("", |(i, _)| &a[i..]);
                        Some(rest.strip_prefix('=').unwrap_or(rest))
                    })
                }
                _ => (a, None),
            };
            let mut value = || value.or_else(|| args.next()).unwrap_or("");
            match name {
                "-X" | "--method" => method = value(),
                "-f" | "--raw-field" | "-F" | "--field" => fields.push(value()),
                "--input" => body = true,
                _ => {}
            }
        }
        if words.get(1) == Some(&"graphql") {
            let reads = fields.iter().any(|f| {
                f.strip_prefix("query=").is_some_and(|q| {
                    let q = q.trim_start();
                    (q.starts_with("query") || q.starts_with('{'))
                        && !q.contains("mutation")
                        && !q.contains("$(")
                })
            });
            return if reads && !body {
                Vec::new()
            } else {
                vec![finding("gh api graphql".into(), CHANGES)]
            };
        }
        let method = match method {
            "" if fields.is_empty() && !body => "GET".to_string(),
            "" => "POST".to_string(),
            m => m.to_uppercase(),
        };
        match method.as_str() {
            "GET" | "HEAD" => Vec::new(),
            m if dynamic(m) => self.unclear(),
            m => vec![finding(format!("gh api {m}"), CHANGES)],
        }
    }

    /// Force pushes and local losses have rules of their own.
    fn git(&self) -> Vec<Finding> {
        let Some(words) = self.words(&GIT, 1) else {
            return Vec::new(); // the general rules read git, too
        };
        let deletes = words.first() == Some(&"push")
            && (self.has(&["--delete", "-d", "--prune", "--mirror"])
                || words[1..].iter().any(|w| w.starts_with(':')));
        if deletes {
            vec![finding("git push --delete".into(), CHANGES)]
        } else {
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(command: &str) -> Vec<String> {
        detect_cli_calls(command).into_iter().map(|f| f.0).collect()
    }

    #[track_caller]
    fn free(commands: &[&str]) {
        for c in commands {
            assert_eq!(keys(c), Vec::<String>::new(), "{c}");
        }
    }

    #[track_caller]
    fn asks(cases: &[(&str, &str)]) {
        for (c, key) in cases {
            assert_eq!(keys(c), [*key], "{c}");
        }
    }

    #[test]
    fn aws() {
        free(&[
            "aws --version",
            "aws sts get-caller-identity",
            "aws --region eu-central-1 --output json ec2 describe-instances --query 'Reservations[].Instances[]'",
            "aws --region=eu-central-1 s3 ls s3://bucket",
            "aws s3 cp s3://bucket/a.txt ./a.txt",
            "aws s3 rm help",
            "aws ec2 wait instance-running --instance-ids i-1",
            "aws ce get-cost-and-usage --time-period Start=2026-12-01,End=2026-12-31",
            "aws ssm get-parameter --name /app/url",
            "aws secretsmanager list-secrets",
            "aws configure list",
        ]);
        asks(&[
            (
                "aws ec2 terminate-instances --instance-ids i-1",
                "aws ec2 terminate-instances",
            ),
            (
                "aws --region eu-central-1 s3 rm s3://b/k --recursive",
                "aws s3 rm",
            ),
            ("aws s3 cp ./a.txt s3://bucket/a.txt", "aws s3 cp"),
            ("aws s3 cp s3://a/k s3://b/k", "aws s3 cp"),
            ("aws s3 cp help s3://b/k", "aws s3 cp"),
            ("aws s3 sync s3://a . --delete", "aws s3 sync"),
            ("aws s3 presign s3://a/k", "aws s3 presign"),
            (
                "aws iam attach-user-policy --user-name x",
                "aws iam attach-user-policy",
            ),
            (
                "aws secretsmanager get-secret-value --secret-id x",
                "aws secretsmanager get-secret-value",
            ),
            (
                "aws ssm get-parameter --name x --with-decryption",
                "aws ssm get-parameter --with-decryption",
            ),
            ("aws ecr get-login-password", "aws ecr get-login-password"),
            (
                "aws lambda get-function --function-name f",
                "aws lambda get-function",
            ),
            (
                "aws configure export-credentials",
                "aws configure export-credentials",
            ),
            ("aws --endpoint-url https://x s3 ls", "aws --endpoint-url"),
            ("aws s3 ls --profile other", "aws --profile"),
        ]);
    }

    #[test]
    fn gcloud() {
        free(&[
            "gcloud version",
            "gcloud compute instances list --project p --format=json",
            "gcloud --project p beta run services describe web --region europe-west3",
            "gcloud projects get-iam-policy p",
            "gcloud logging read 'severity>=ERROR' --limit 10",
            "gcloud storage ls gs://b",
            "gcloud auth list",
            "gcloud deploy releases list",
            "gcloud config get-value project",
            "gcloud projects describe \"$GCP_PROJECT\" --format=json",
            "gcloud services list --enabled",
            "gcloud asset search-all-resources --scope=projects/$P --limit=50",
            "gsutil ls",
            "bq ls",
        ]);
        asks(&[
            (
                "gcloud compute instances delete list --quiet",
                "gcloud compute instances delete",
            ),
            ("gcloud alpha run deploy web --image x", "gcloud run deploy"),
            (
                "gcloud projects add-iam-policy-binding p --member m",
                "gcloud projects add-iam-policy-binding",
            ),
            (
                "gcloud secrets versions access latest --secret s",
                "gcloud secrets versions access",
            ),
            (
                "gcloud auth print-access-token",
                "gcloud auth print-access-token",
            ),
            (
                "gcloud container clusters get-credentials c",
                "gcloud container clusters get-credentials",
            ),
            ("gcloud compute ssh vm", "gcloud compute ssh"),
            (
                "gcloud projects list --impersonate-service-account a@b",
                "gcloud --impersonate-service-account",
            ),
            ("bq query 'select 1'", "bq query"),
            ("gsutil rm gs://b/k", "gsutil rm"),
        ]);
    }

    #[test]
    fn hcloud() {
        free(&[
            "hcloud version",
            "hcloud server list -o json",
            "hcloud all list --paid",
            "hcloud server describe web",
            "hcloud server ip web",
            "hcloud zone rrset list example.com",
            "hcloud context active",
            "hcloud server delete --help",
        ]);
        asks(&[
            ("hcloud server delete web", "hcloud server delete"),
            (
                "hcloud server create --name web --type cx22",
                "hcloud server create",
            ),
            (
                "hcloud firewall replace-rules fw --rules-file r",
                "hcloud firewall replace-rules",
            ),
            ("hcloud server poweroff web", "hcloud server poweroff"),
            (
                "hcloud server unheard-of web",
                "hcloud server unheard-of web",
            ),
            (
                "hcloud server request-console web",
                "hcloud server request-console",
            ),
            ("hcloud server ssh web ls", "hcloud server ssh"),
            ("hcloud server ssh web -- x --help", "hcloud server ssh"),
            ("hcloud api /servers", "hcloud api"),
            (
                "hcloud config list --allow-sensitive",
                "hcloud --allow-sensitive",
            ),
            (
                "hcloud --endpoint https://x server list",
                "hcloud --endpoint",
            ),
        ]);
    }

    #[test]
    fn forges() {
        free(&[
            "gh auth status",
            "gh pr merge --help",
            "gh -R o/r pr list --json number",
            "gh pr create --title t --body-file b.md",
            "gh pr comment 1 --body x",
            "gh pr review 1 --comment --body x",
            "gh issue create --title t --body b",
            "gh run view 1 --log-failed",
            "gh api repos/o/r/pulls/1/comments --paginate",
            "gh api --method GET search/issues -f q=x",
            "gh api graphql -f query='query { viewer { login } }'",
            "git push -u origin feature",
            "git -C repo commit -m 'gh pr merge 1'",
            "git commit -m 'aws s3 rm'",
        ]);
        asks(&[
            ("gh pr merge 1 --squash", "gh pr merge"),
            ("gh pr review 1 --approve", "gh pr review"),
            ("gh pr close 1 -d", "gh pr close"),
            ("gh release create v1", "gh release create"),
            ("gh workflow run deploy.yml", "gh workflow run"),
            ("gh run rerun 1", "gh run rerun"),
            ("gh repo delete o/r --yes", "gh repo delete"),
            ("gh secret set X --body y", "gh secret set"),
            ("gh auth token", "gh auth token"),
            ("gh extension install o/x", "gh extension install"),
            ("gh unknown-extension", "gh unknown-extension"),
            ("gh api repos/o/r/issues -f title=x", "gh api POST"),
            ("gh api -XDELETE repos/o/r", "gh api DELETE"),
            ("gh api repos/o/r --method=patch", "gh api PATCH"),
            ("gh api graphql -f query='mutation { x }'", "gh api graphql"),
            ("git push origin --delete old", "git push --delete"),
            ("git push origin :old", "git push --delete"),
        ]);
    }

    #[test]
    fn found_inside_other_commands() {
        for c in [
            "cd x && hcloud server delete web",
            "echo ok; hcloud server delete web",
            "HCLOUD_TOKEN=x hcloud server delete web",
            "sudo -u bob hcloud server delete web",
            "env A=1 timeout 5 hcloud server delete web",
            "bash -c 'hcloud server delete web'",
            "echo $(hcloud server delete web)",
            "for s in a b; do hcloud server delete $s; done",
            "echo a | xargs -n1 hcloud server delete",
            "/usr/local/bin/hcloud server delete web",
            "h''cloud server delete web",
            "hcloud server delete web > log 2>&1",
            "bash <<'EOF'\nhcloud server delete web\nEOF",
        ] {
            assert!(keys(c).contains(&"hcloud server delete".to_string()), "{c}");
        }
        free(&[
            "echo 'hcloud server delete web'",
            "cat > notes.md <<'EOF'\nhcloud server delete web\nEOF",
            "grep -r 'aws s3 rm' .",
            "ls aws gcloud",
        ]);
        let both = keys("aws s3 rm s3://a/b && hcloud server create --name x");
        assert_eq!(both, ["aws s3 rm", "hcloud server create"]);
    }

    /// Approving one unreadable command must not approve another one.
    #[test]
    fn unreadable_commands_are_keyed_by_their_text() {
        for c in [
            "hcloud $RESOURCE list",
            "aws --unknown x s3 ls",
            "gcloud compute $KIND list",
            "gh $X",
        ] {
            assert_eq!(keys(c), [c], "{c}");
        }
    }
}
