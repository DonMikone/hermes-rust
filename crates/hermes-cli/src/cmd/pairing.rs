//! `hermes-rs pairing …` (upstream `hermes_cli/pairing.py`).

use crate::cli::{PairingArgs, PairingCmd};
use hermes_gateway::pairing::PairingStore;
use serde_json::Value;
use std::path::Path;

fn list(store: &PairingStore) -> std::io::Result<()> {
    let pending = store.list_pending(None)?;
    let approved = store.list_approved(None);
    if pending.is_empty() && approved.is_empty() {
        println!("No pairing data found. No one has tried to pair yet~");
        return Ok(());
    }
    if pending.is_empty() {
        println!("\n  No pending pairing requests.");
    } else {
        println!("\n  Pending Pairing Requests ({}):", pending.len());
        println!(
            "  {:<12} {:<18} {:<20} {:<20} Age",
            "Platform", "Request ID", "User ID", "Name"
        );
        println!(
            "  {:<12} {:<18} {:<20} {:<20} ---",
            "--------", "----------", "-------", "----"
        );
        for p in &pending {
            let rid = if p.request_id.is_empty() {
                "-"
            } else {
                &p.request_id
            };
            println!(
                "  {:<12} {rid:<18} {:<20} {:<20} {}m ago",
                p.platform, p.user_id, p.user_name, p.age_minutes
            );
        }
        println!("\n  Approve with: hermes-rs pairing approve <platform> <request-id>");
        println!("  The code the bot DM'd the user also works if they relay it.");
    }
    if approved.is_empty() {
        println!("\n  No approved users.");
    } else {
        println!("\n  Approved Users ({}):", approved.len());
        println!("  {:<12} {:<20} {:<20}", "Platform", "User ID", "Name");
        println!("  {:<12} {:<20} {:<20}", "--------", "-------", "----");
        for a in &approved {
            let g = |k: &str| a.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            println!(
                "  {:<12} {:<20} {:<20}",
                g("platform"),
                g("user_id"),
                g("user_name")
            );
        }
    }
    println!();
    Ok(())
}

/// Entry.
pub(crate) fn run(home: &Path, a: PairingArgs) -> i32 {
    let Some(cmd) = a.command else {
        println!("Usage: hermes-rs pairing {{list|approve|revoke|clear-pending}}");
        println!("Run 'hermes-rs pairing --help' for details.");
        return 0;
    };
    let store = match PairingStore::open(home) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Error: {e}");
            return 1;
        }
    };
    let r: std::io::Result<()> = (|| {
        match cmd {
            PairingCmd::List => list(&store)?,
            PairingCmd::Approve { platform, code } => {
                let platform = platform.trim().to_lowercase();
                let code = code.trim().to_string();
                let result = if PairingStore::looks_like_request_id(&code) {
                    store.approve_request(&platform, &code)?
                } else {
                    store.approve_code(&platform, &code.to_uppercase())?
                };
                if let Some(r) = result {
                    let uid = r.get("user_id").and_then(Value::as_str).unwrap_or("");
                    let name = r.get("user_name").and_then(Value::as_str).unwrap_or("");
                    let display = if name.is_empty() {
                        uid.to_string()
                    } else {
                        format!("{name} ({uid})")
                    };
                    println!("\n  Approved! User {display} on {platform} can now use the bot~");
                    println!("  They'll be recognized automatically on their next message.\n");
                } else if store.is_locked_out(&platform) {
                    println!(
                        "\n  Platform '{platform}' is locked out after too many failed approval attempts."
                    );
                    println!(
                        "  To reset sooner, delete the '_lockout:{platform}' entry from ~/.hermes/platforms/pairing/_rate_limits.json\n"
                    );
                } else {
                    println!(
                        "\n  Pairing request or code '{code}' not found or expired for platform '{platform}'."
                    );
                    println!("  Run 'hermes-rs pairing list' to see pending requests.\n");
                }
            }
            PairingCmd::Revoke { platform, user_id } => {
                let platform = platform.trim().to_lowercase();
                if store.revoke(&platform, &user_id)? {
                    println!("\n  Revoked access for user {user_id} on {platform}.\n");
                } else {
                    println!("\n  User {user_id} not found in approved list for {platform}.\n");
                }
            }
            PairingCmd::ClearPending => {
                let n = store.clear_pending(None)?;
                if n > 0 {
                    println!("\n  Cleared {n} pending pairing request(s).\n");
                } else {
                    println!("\n  No pending requests to clear.\n");
                }
            }
        }
        Ok(())
    })();
    match r {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("Error: {e}");
            1
        }
    }
}
