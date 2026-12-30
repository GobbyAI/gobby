//! `gobby cutover`: builds, proves and promotes the whole native binary set.

use super::operator::OperatorOutput;
use super::operator_dispatch::{not_ported, OperatorContext};

#[cfg(all(test, unix))]
mod promote;
#[cfg(all(test, unix))]
#[path = "cutover/tests.rs"]
mod tests;

/// What a cutover asks of the daemon that is running now.
#[cfg(all(test, unix))]
trait Host {
    /// A database variable of this process. Kept out of the context, whose `Debug` would print it.
    fn variable(&self, name: &str) -> Option<std::ffi::OsString>;
    /// Why this caller may not activate a daemon.
    fn admission(&self) -> Option<&'static str>;
    /// Refuses while a restart-protected run is active, or waits for it.
    fn protected_runs(&self, wait: bool) -> Result<(), String>;
    fn stop(&self) -> Result<(), String>;
    fn start(&self) -> Result<(), String>;
}

pub async fn run(_arguments: &[String], _context: &OperatorContext) -> OperatorOutput {
    not_ported("cutover")
}

#[cfg(all(test, unix))]
fn execute(_arguments: &[String], _context: &OperatorContext, _host: &impl Host) -> OperatorOutput {
    not_ported("cutover")
}
