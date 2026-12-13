//! The owned session expiry steps as native steps of the hourly expiry pass. Nothing binds
//! them yet, so Python stays their only owner.

use std::io;
use std::sync::Arc;

use gobby_core::family::ConfigEpoch;
use gobby_sessions::jobs::ExpiryStep;
use gobby_sessions::mutate::StatusSink;
use tokio::sync::watch;

use crate::periodic::natives::NativeContext;
use crate::periodic::{NativeFuture, NativeOutcome, NativeStep, NativeStop, SegmentSpec};

/// Each owned step with its segment, in the order the pass runs them.
pub fn expiry_steps(
    _context: &NativeContext<'_>,
    _config: &watch::Receiver<ConfigEpoch>,
    _sink: &StatusSink,
) -> io::Result<Vec<(SegmentSpec, Arc<dyn NativeStep>)>> {
    Ok(ExpiryStep::ALL
        .into_iter()
        .map(|step| {
            let segment = SegmentSpec::Native {
                step: step.name().to_owned(),
                skip_rest_on_error: true,
                error_scope: "expire-pass".to_owned(),
            };
            (segment, Arc::new(Expiry) as Arc<dyn NativeStep>)
        })
        .collect())
}

struct Expiry;

impl NativeStep for Expiry {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        Box::pin(async {
            NativeOutcome {
                ok: true,
                error: None,
            }
        })
    }
}
