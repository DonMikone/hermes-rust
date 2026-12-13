//! Image attachments for `/image`, `/paste` and `chat --image`: OpenAI `image_url` content parts
//! (data URLs) and clipboard capture (`hermes_cli/clipboard.py`).

use base64::Engine;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// MIME type by extension (`png`, `jpg/jpeg`, `gif`, `webp`, `bmp`).
pub(crate) fn mime_for(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        _ => return None,
    })
}

/// A content part carrying `path` as a base64 data URL.
pub(crate) fn image_part(path: &Path) -> Result<Value, String> {
    let mime =
        mime_for(path).ok_or_else(|| format!("Not a supported image type: {}", path.display()))?;
    let bytes = std::fs::read(path).map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
    Ok(json!({"type": "image_url", "image_url": {"url": format!("data:{mime};base64,{b64}")}}))
}

/// Expand `~` and resolve a user-typed path against the cwd.
pub(crate) fn resolve_path(raw: &str) -> PathBuf {
    let raw = raw.trim().trim_matches(['"', '\'']);
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = std::env::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

/// Save the clipboard image (if any) under `<home>/image_cache/` and return its path.
/// macOS: `osascript` (PNGf); Wayland: `wl-paste`; X11: `xclip`; Windows: PowerShell.
pub(crate) fn paste_clipboard_image(home: &Path) -> Option<PathBuf> {
    let dir = home.join("image_cache");
    std::fs::create_dir_all(&dir).ok()?;
    let out = dir.join(format!(
        "clipboard_{}.png",
        chrono::Local::now().format("%Y%m%d_%H%M%S")
    ));
    let ok = if cfg!(target_os = "macos") {
        let script = format!(
            "set f to (open for access POSIX file \"{}\" with write permission)\ntry\nwrite (the clipboard as «class PNGf») to f\nend try\nclose access f",
            out.display()
        );
        std::process::Command::new("osascript")
            .args(["-e", &script])
            .output()
            .is_ok_and(|o| o.status.success())
    } else if cfg!(windows) {
        let ps = format!(
            "Add-Type -AssemblyName System.Windows.Forms; $i=[System.Windows.Forms.Clipboard]::GetImage(); if ($i) {{ $i.Save('{}') }}",
            out.display()
        );
        std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", &ps])
            .output()
            .is_ok_and(|o| o.status.success())
    } else {
        let try_cmd = |prog: &str, args: &[&str]| {
            std::process::Command::new(prog)
                .args(args)
                .output()
                .ok()
                .filter(|o| o.status.success() && !o.stdout.is_empty())
                .is_some_and(|o| std::fs::write(&out, o.stdout).is_ok())
        };
        try_cmd("wl-paste", &["--no-newline", "--type", "image/png"])
            || try_cmd(
                "xclip",
                &["-selection", "clipboard", "-t", "image/png", "-o"],
            )
    };
    let size = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
    if ok && size > 0 {
        Some(out)
    } else {
        let _ = std::fs::remove_file(&out);
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_part_is_a_data_url() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.PNG");
        std::fs::write(&p, [1u8, 2, 3]).unwrap();
        let part = image_part(&p).unwrap();
        assert_eq!(part["image_url"]["url"], "data:image/png;base64,AQID");
        assert!(image_part(&dir.path().join("a.txt")).is_err());
    }
}
