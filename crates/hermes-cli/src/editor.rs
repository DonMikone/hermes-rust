//! `_compose_in_editor`: edit a prompt in `$VISUAL`/`$EDITOR` (tempfile suffix `.md`).

/// Open `initial` in the user's editor and return the saved text (trailing newline trimmed).
/// Blocking; the caller suspends its terminal UI around it.
pub(crate) fn compose(initial: &str) -> std::io::Result<String> {
    let file = tempfile::Builder::new()
        .prefix("hermes-prompt-")
        .suffix(".md")
        .tempfile()?;
    std::fs::write(file.path(), initial)?;
    let editor = command();
    // `$EDITOR` may carry arguments (`code -w`).
    let mut parts = editor.split_whitespace();
    let prog = parts.next().unwrap_or("vi");
    let status = std::process::Command::new(prog)
        .args(parts)
        .arg(file.path())
        .status()?;
    if !status.success() {
        return Err(std::io::Error::other(format!(
            "editor exited with {status}"
        )));
    }
    let text = std::fs::read_to_string(file.path())?;
    Ok(text.trim_end_matches('\n').to_string())
}

/// `$VISUAL`, else `$EDITOR`, else `notepad`/`vi` (may carry arguments, e.g. `code -w`).
pub(crate) fn command() -> String {
    std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| if cfg!(windows) { "notepad" } else { "vi" }.into())
}
