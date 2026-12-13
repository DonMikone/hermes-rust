//! `hermes-rs model` (upstream interactive provider/model picker): the setup wizard's model step.

use crate::cli::ModelArgs;
use std::path::Path;

/// Entry.
pub(crate) fn run(home: &Path, _a: ModelArgs) -> i32 {
    crate::setup::run_section(home, "model")
}
