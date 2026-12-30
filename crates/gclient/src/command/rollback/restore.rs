use super::{OperatorOutput, failed};

pub(super) fn run() -> OperatorOutput {
    failed("Error: gobby rollback restore is not ported yet.\n".into())
}

#[cfg(all(test, unix))]
pub(super) fn execute(
    _arguments: &[String],
    _bin_dir: &std::path::Path,
    _now: std::time::SystemTime,
    _source: gobby_core::installed_set::promotion::restore::RestoreSource<'_>,
    _host: &impl crate::command::cutover::Host,
    _prove: impl FnOnce(Option<&std::path::Path>) -> Option<String>,
    _verify: impl FnOnce(&std::path::Path) -> std::io::Result<()>,
) -> OperatorOutput {
    run()
}
