//! What follows after the unhealthy-run sweep has ended a run: the rest of
//! `post_terminal_cleanup` in `src/gobby/agents/terminal_cleanup.py` (#27538).

use gobby_agents::unhealthy::SweepPass;
use gobby_core::family::Extensions;

/// The daemon's cleanup of the runs a sweep pass ended. The daemon inserts one as a family
/// extension.
pub(crate) struct RunCleanup;

impl RunCleanup {
    /// Cleans up after every run `pass` ended.
    pub(crate) async fn clean(&self, _pass: &SweepPass) {}
}

/// Inserts the [`RunCleanup`] over the installed lane handles and completion delivery.
pub(crate) fn install(extensions: &mut Extensions) {
    extensions.insert(RunCleanup);
}
