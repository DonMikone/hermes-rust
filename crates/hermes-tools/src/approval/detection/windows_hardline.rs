//! Windows hardline helpers (`approval/detection/windows_hardline.py`); the rules themselves are
//! part of the hardline table.

use crate::approval::pyre::Re;
use std::sync::LazyLock;

static UNGUARDED_RE: LazyLock<Re> =
    LazyLock::new(|| Re::table("windows_hardline._WHATIF_STATEMENT_UNGUARDED_RE"));
static OTHER_RE: LazyLock<Re> =
    LazyLock::new(|| Re::table("windows_hardline._WHATIF_OTHER_HARDLINE_RE"));

/// Whether every guarded cmdlet in `command` previews (`-WhatIf` per statement, nothing else
/// destructive anywhere).
pub fn whatif_preview_is_real(command: &str) -> bool {
    if OTHER_RE.is_match(command) {
        return false;
    }
    !command
        .split(['\r', '\n', '\u{85}', '\u{2028}', '\u{2029}', ';', '&', '|'])
        .any(|s| UNGUARDED_RE.is_match(s))
}
