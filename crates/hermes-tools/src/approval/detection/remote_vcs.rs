//! Remote repository writes refused with nobody present (`approval/detection/remote_vcs.py`).

use super::budget;
use super::patterns::{Capped, SCAN_INCOMPLETE_DESCRIPTION, lower_preserving_flags};
use super::wrappers::hardline_detection_variants;
use crate::approval::pyre::{IS, Re, entry};
use std::sync::LazyLock;

pub const GH_PR_MERGE_DESCRIPTION: &str = "gh pr merge (merges a pull request)";
pub const GH_API_WRITE_DESCRIPTION: &str =
    "gh api write (POST/PUT/PATCH/DELETE or GraphQL mutation)";
pub const GH_RELEASE_DESCRIPTION: &str = "gh release create/delete";
pub const GH_RELEASE_EDIT_DESCRIPTION: &str = "gh release edit (changes a published release)";
pub const GIT_PUSH_DEFAULT_BRANCH_DESCRIPTION: &str = "git push to main/master (default branch)";
pub const GIT_PUSH_ALL_DESCRIPTION: &str = "git push --all/--mirror (includes the default branch)";

static RULES: LazyLock<Vec<(Re, &'static str)>> = LazyLock::new(|| {
    entry("remote_writes")
        .as_array()
        .expect("remote_writes")
        .iter()
        .map(|r| {
            let r = r.as_array().expect("rule");
            (
                Re::new(r[0].as_str().expect("re"), IS),
                r[1].as_str().expect("desc"),
            )
        })
        .collect()
});

/// Every remote repository write in `command`, in rule order; a command too complex to scan to
/// the end counts as a write.
pub fn detect_remote_writes(command: &str) -> Vec<String> {
    let (mut found, tripped) = budget::with_budget(command, || {
        let mut found: Vec<&'static str> = Vec::new();
        hardline_detection_variants(command, &mut Capped::off(), &mut |v| {
            if budget::tripped() {
                return true;
            }
            let lowered = lower_preserving_flags(&v);
            for (re, d) in RULES.iter() {
                if !found.contains(d) && re.is_match(&lowered) {
                    found.push(d);
                }
            }
            false
        });
        found.into_iter().map(String::from).collect::<Vec<_>>()
    });
    if tripped {
        found.push(SCAN_INCOMPLETE_DESCRIPTION.to_string());
    }
    found
}
