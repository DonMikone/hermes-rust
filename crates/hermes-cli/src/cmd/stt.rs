//! `hermes-rs stt install|transcribe|languages` (Rust-own local STT via transcribe.cpp).

use crate::cli::{SttArgs, SttCmd};
use hermes_stt::local;
use std::io::Write;
use std::path::Path;

/// Apply the installer's config writes (`hermes_rs.stt.quant`, `stt.provider`, …).
pub(crate) fn apply_config(
    home: &Path,
    writes: Vec<(String, serde_json::Value)>,
) -> Result<(), String> {
    for (k, v) in writes {
        hermes_core::config::write_config_key(home, &k, Some(v)).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// `stt install [--quant Q] [--language L]`; returns the exit code.
pub(crate) async fn install(home: &Path, quant: Option<&str>, language: Option<&str>) -> i32 {
    let config = hermes_core::Config::load(home).unwrap_or_default();
    let quant = match quant {
        Some(q) => q.to_string(),
        None => match local::configured_quant(&config) {
            Ok(q) => q.name.to_string(),
            Err(e) => {
                eprintln!("Error: {e}");
                return 1;
            }
        },
    };
    if let Some(l) = language
        && local::language_hint(l).is_none()
    {
        let codes: Vec<&str> = local::SUPPORTED_LANGUAGES.iter().map(|(c, _)| *c).collect();
        eprintln!(
            "Error: unsupported language '{l}' (supported: {})",
            codes.join(", ")
        );
        return 2;
    }
    let mut last = (String::new(), 0u64);
    let mut progress = |name: &str, done: u64, total: Option<u64>| {
        let mb = done / (1024 * 1024);
        if last.0 != name || mb >= last.1 + 16 || total == Some(done) {
            last = (name.to_string(), mb);
            match total {
                Some(t) if t > 0 => eprint!("\r  {name}: {mb} / {} MB", t / (1024 * 1024)),
                _ => eprint!("\r  {name}: {mb} MB"),
            }
            let _ = std::io::stderr().flush();
        }
    };
    let writes = match local::install(home, &quant, language, &mut progress).await {
        Ok(w) => w,
        Err(e) => {
            eprintln!("\nError: {e}");
            return 1;
        }
    };
    eprintln!();
    if let Err(e) = apply_config(home, writes) {
        eprintln!("Error: {e}");
        return 1;
    }
    println!(
        "✓ Local STT installed ({quant}) in {}",
        local::cache_dir(home).display()
    );
    println!("  stt.provider: {}", local::PROVIDER_NAME);
    0
}

/// Entry.
pub(crate) fn run(home: &Path, a: SttArgs) -> i32 {
    match a.command {
        SttCmd::Install { quant, language } => {
            if let Err(code) = crate::python_owner_guard(home) {
                return code;
            }
            crate::block_on(install(home, quant.as_deref(), language.as_deref()))
        }
        SttCmd::Transcribe {
            input,
            output,
            language,
        } => {
            let config = hermes_core::Config::load(home).unwrap_or_default();
            let q = match local::configured_quant(&config) {
                Ok(q) => q,
                Err(e) => {
                    eprintln!("Error: {e}");
                    return 1;
                }
            };
            match local::transcribe_to_file(
                home,
                Path::new(&input),
                Path::new(&output),
                &language,
                q.name,
            ) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("Error: {e}");
                    1
                }
            }
        }
        SttCmd::Languages => {
            for (code, name) in local::SUPPORTED_LANGUAGES {
                println!("{code}  {name}");
            }
            0
        }
    }
}
