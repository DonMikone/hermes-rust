//! `--version` / `-V` (upstream `print_fast_version_info`; the Python, SDK and install-method lines
//! are replaced by the hermes-rs build line). Touches neither config nor state.

/// `hermes-rs <ver> (upstream b071c23b, rustc <ver>, <target>)`.
pub(crate) fn line() -> String {
    format!(
        "hermes-rs {} (upstream {}, rustc {}, {})",
        env!("CARGO_PKG_VERSION"),
        &hermes_core::constants::UPSTREAM_PIN[..8],
        env!("HERMES_RS_RUSTC"),
        env!("HERMES_RS_TARGET"),
    )
}

/// Directory of the running binary.
pub(crate) fn install_dir() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.display().to_string()))
        .unwrap_or_default()
}

/// The full `--version` text: build line + `Install directory: <dir of the binary>`.
pub(crate) fn long() -> String {
    format!("{}\nInstall directory: {}", line(), install_dir())
}

#[cfg(test)]
mod tests {
    /// Go `TestModuleVersion` analogue: the line carries the crate version and the upstream pin.
    #[test]
    fn version_line_format() {
        let l = super::line();
        assert!(
            l.starts_with(&format!(
                "hermes-rs {} (upstream b071c23b, rustc ",
                env!("CARGO_PKG_VERSION")
            )),
            "{l}"
        );
        assert!(
            l.ends_with(&format!(", {})", env!("HERMES_RS_TARGET"))),
            "{l}"
        );
        assert!(super::long().contains("\nInstall directory: "));
    }
}
