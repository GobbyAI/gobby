//! Dormant `gobby rollback` verbs, as `src/gobby/cli/rollback.py` prints them: list, pin,
//! pin extend, unpin, hold set, hold extend, hold status and burn.

use std::path::Path;
use std::time::SystemTime;

use super::operator::OperatorOutput;

#[cfg(test)]
mod tests;

/// Runs `gobby rollback ARGUMENTS` against the generation store under `bin_dir`.
///
/// `session_env` is `$GOBBY_SESSION_ID` and `now` is the current time.
pub fn run(
    arguments: &[String],
    bin_dir: &Path,
    session_env: Option<&str>,
    now: SystemTime,
) -> OperatorOutput {
    let _ = (arguments, bin_dir, session_env, now);
    OperatorOutput {
        exit: 1,
        stderr: "Error: gobby rollback is not implemented\n".into(),
        ..OperatorOutput::default()
    }
}
