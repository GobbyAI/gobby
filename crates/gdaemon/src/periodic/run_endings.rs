//! The agent monitor's `reconcile-pending-terminations` and `initialization-timeout` steps
//! (#27256). Dormant until their cut is made active.

use std::io;
use std::sync::Arc;

use super::natives::{NativeContext, NativeEntry};
use super::{NativeFuture, NativeOutcome, NativeStep, NativeStop, agent_monitor, unhealthy_agents};

pub(super) const RECONCILE: NativeEntry = NativeEntry::existing(
    agent_monitor::GROUP,
    "reconcile-pending-terminations",
    Some("agents"),
    false,
    reconcile,
)
.cut(unhealthy_agents::CUT, cut_active);

pub(super) const INITIALIZATION_TIMEOUT: NativeEntry = NativeEntry::existing(
    agent_monitor::GROUP,
    "initialization-timeout",
    Some("agents"),
    false,
    initialization_timeout,
)
.cut(unhealthy_agents::CUT, cut_active);

fn cut_active(_id: &str, _context: &NativeContext<'_>) -> bool {
    false
}

/// Builds the step that carries out the terminations recorded for this machine's runs.
pub(crate) fn reconcile(_context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    Ok(Arc::new(Unwritten))
}

/// Builds the step that ends the runs whose provider never initialized.
pub(crate) fn initialization_timeout(
    _context: &NativeContext<'_>,
) -> io::Result<Arc<dyn NativeStep>> {
    Ok(Arc::new(Unwritten))
}

struct Unwritten;

impl NativeStep for Unwritten {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        Box::pin(async {
            NativeOutcome {
                ok: true,
                error: None,
                next_delay: None,
                count: Some(0),
            }
        })
    }
}
