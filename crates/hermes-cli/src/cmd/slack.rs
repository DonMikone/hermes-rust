//! `hermes-rs slack manifest` (upstream `hermes_cli/slack_cli.py::slack_manifest_command`).

use crate::cli::{SlackArgs, SlackCmd, SlackManifestArgs};
use hermes_platforms::slack::manifest::{self, ManifestOpts, Mode};
use std::path::Path;

const LONG_MIN: usize = 175;
const LONG_MAX: usize = 4000;

pub(crate) fn run(home: &Path, a: SlackArgs) -> i32 {
    match a.command {
        SlackCmd::Manifest(m) => manifest_cmd(home, m),
    }
}

fn fail(msg: &str) -> i32 {
    eprintln!("hermes-rs slack manifest: {msg}");
    2
}

fn manifest_cmd(home: &Path, a: SlackManifestArgs) -> i32 {
    if a.slashes_only && (a.long_description.is_some() || a.long_description_file.is_some()) {
        return fail("long description options cannot be used with --slashes-only");
    }
    let mut long = a.long_description;
    if let Some(p) = &a.long_description_file {
        match std::fs::read_to_string(p) {
            Ok(s) => long = Some(s.strip_prefix('\u{feff}').map(str::to_owned).unwrap_or(s)),
            Err(e) => {
                return fail(&format!(
                    "cannot read long description from {}: {e}",
                    p.display()
                ));
            }
        }
    }
    if let Some(l) = &long {
        let n = l.chars().count();
        if n < LONG_MIN {
            return fail(&format!(
                "long description must be at least {LONG_MIN} characters (got {n})"
            ));
        }
        if n > LONG_MAX {
            return fail(&format!(
                "long description must be at most {LONG_MAX} characters (got {n})"
            ));
        }
    }
    let config = hermes_core::Config::load(home).unwrap_or_default();
    let env = std::env::var("HERMES_LANGUAGE").ok();
    let lang = hermes_core::i18n::resolve_language(
        home,
        env.as_deref(),
        config.get_str("display.language"),
    );
    let value = if a.slashes_only {
        manifest::slash_commands(home, &lang)
    } else {
        manifest::build_manifest(&ManifestOpts {
            home: home.to_path_buf(),
            lang,
            name: a
                .name
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Hermes".into()),
            description: a.description.unwrap_or_default(),
            mode: if a.agent_view {
                Mode::Agent
            } else if a.no_assistant {
                Mode::None
            } else {
                Mode::Assistant
            },
            long_description: long,
        })
    };
    let payload = serde_json::to_string_pretty(&value).unwrap_or_default() + "\n";
    let Some(target) = a.write else {
        print!("{payload}");
        return 0;
    };
    let target = target.unwrap_or_else(|| home.join("slack-manifest.json"));
    if let Err(e) = target
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&target, payload))
    {
        eprintln!("Error: {}: {e}", target.display());
        return 1;
    }
    let t = target.display();
    eprintln!("Slack manifest written to: {t}");
    eprintln!(
        "\nNext steps:\n  1. Open https://api.slack.com/apps and pick your Hermes app\n     (or create a new one: Create New App → From an app manifest).\n  2. Features → App Manifest → paste the contents of\n     {t}\n  3. Save; Slack will prompt to reinstall the app if scopes or\n     slash commands changed.\n  4. Make sure Socket Mode is enabled and you have a bot token\n     (xoxb-...) and app token (xapp-...) configured via\n     `hermes-rs setup`.\n"
    );
    0
}
