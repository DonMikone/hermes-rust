//! `hermes-rs pause` / `hermes-rs resume` (upstream `hermes_cli/subcommands/pause.py`): the global
//! emergency stop. In-flight work is never killed; dispatch resumes on the next tick.

use hermes_core::estop;
use std::path::Path;

pub(crate) fn pause(home: &Path, reason: Option<&str>) -> i32 {
    match pause_text(home, reason) {
        Ok(s) => {
            print!("{s}");
            0
        }
        Err(e) => {
            eprintln!("hermes-rs pause: {e}");
            1
        }
    }
}

pub(crate) fn resume(home: &Path) -> i32 {
    match resume_text(home) {
        Ok(s) => {
            print!("{s}");
            0
        }
        Err(e) => {
            eprintln!("hermes-rs resume: {e}");
            1
        }
    }
}

fn pause_text(home: &Path, reason: Option<&str>) -> std::io::Result<String> {
    let already = estop::is_engaged(home);
    let path = estop::engage(home, reason)?;
    let verb = if already {
        "Still paused"
    } else {
        "Hermes paused"
    };
    let detail = estop::state(home)
        .and_then(|s| s.reason)
        .map_or_else(String::new, |r| format!(" — reason: {r}"));
    Ok(format!(
        "⏸️  {verb}{detail}\n    sentinel: {}\n    Cron dispatch and new gateway turns are on hold. In-flight work keeps running.\n    Run `hermes-rs resume` to lift the pause.\n",
        path.display()
    ))
}

fn resume_text(home: &Path) -> std::io::Result<String> {
    Ok(if estop::disengage(home)? {
        "▶️  Hermes resumed — dispatch picks up on the next tick.\n".to_owned()
    } else {
        format!(
            "Hermes is not paused (no sentinel at {}).\n",
            home.join(estop::SENTINEL_NAME).display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_then_resume_output() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let sentinel = home.join("ESTOP");
        let first = pause_text(home, Some("deploy")).unwrap();
        assert_eq!(
            first,
            format!(
                "⏸️  Hermes paused — reason: deploy\n    sentinel: {}\n    Cron dispatch and new gateway turns are on hold. In-flight work keeps running.\n    Run `hermes-rs resume` to lift the pause.\n",
                sentinel.display()
            )
        );
        let again = pause_text(home, None).unwrap();
        assert!(again.starts_with("⏸️  Still paused\n"), "{again}");
        assert_eq!(
            resume_text(home).unwrap(),
            "▶️  Hermes resumed — dispatch picks up on the next tick.\n"
        );
        assert!(!sentinel.exists());
        assert_eq!(
            resume_text(home).unwrap(),
            format!(
                "Hermes is not paused (no sentinel at {}).\n",
                sentinel.display()
            )
        );
    }
}
