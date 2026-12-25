//! Hourly code-index prune step.

use std::io;
use std::sync::Arc;

use gobby_core::periodic::{NativeContext, NativeFuture, NativeOutcome, NativeStep, NativeStop};

pub fn prune_step(_context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    Ok(Arc::new(Prune))
}

struct Prune;

impl NativeStep for Prune {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        Box::pin(async {
            NativeOutcome {
                ok: true,
                error: None,
                next_delay: None,
                count: None,
            }
        })
    }
}
