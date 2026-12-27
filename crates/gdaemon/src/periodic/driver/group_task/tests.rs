//! One group task's iteration over a plan given directly. The driver admits no plan with a
//! Python segment and no worker, so the no-worker arm is reached only from here (R44d).

use std::sync::atomic::{AtomicUsize, Ordering};

use gobby_core::periodic::{NativeFuture, NativeOutcome, NativeStep};

use super::*;
use crate::periodic::registry::{Cadence, GroupOrigin, SegmentSpec};

/// A native step that counts its runs and succeeds at once.
struct CountingNative(Arc<AtomicUsize>);

impl NativeStep for CountingNative {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        let runs = Arc::clone(&self.0);
        Box::pin(async move {
            runs.fetch_add(1, Ordering::SeqCst);
            NativeOutcome {
                ok: true,
                error: None,
                next_delay: None,
                count: None,
            }
        })
    }
}

fn native_segment(step: &str, error_scope: &str) -> PlanSegment {
    PlanSegment::Native {
        step: step.to_owned(),
        skip_rest_on_error: false,
        error_scope: error_scope.to_owned(),
    }
}

#[tokio::test(start_paused = true)]
async fn r44d_no_worker_python_segment_still_runs_a_later_own_scope_native() {
    let runs = Arc::new(AtomicUsize::new(0));
    let spec = GroupSpec {
        group: "alpha".to_owned(),
        origin: GroupOrigin::WorkerRow,
        segments: vec![
            SegmentSpec::Python {
                steps: vec!["first".to_owned()],
            },
            SegmentSpec::Native {
                step: "own-step".to_owned(),
                skip_rest_on_error: false,
                error_scope: "own".to_owned(),
            },
            SegmentSpec::Python {
                steps: vec!["closing".to_owned()],
            },
        ],
        slots: Vec::new(),
        node_slots: None,
        hub_only: false,
        iteration_timeout: None,
        cadence: Cadence {
            first_run: Duration::ZERO,
            next: Duration::from_secs(60),
        },
    };
    let registry = Arc::new(Registry::new(vec![spec.clone()]));
    let bound = registry.bind_native("own-step", Arc::new(CountingNative(Arc::clone(&runs))));
    assert_eq!(bound, Ok(()), "binding before start is accepted");
    let (_mode, mode) = watch::channel(Mode::Run);
    let (_native_stop, native_stop) = watch::channel(false);
    let mut task = GroupTask {
        registry,
        index: 0,
        spec,
        mode,
        native_stop,
        authority: None,
        generation: None,
        due: None,
    };
    let plan = [
        PlanSegment::Python,
        native_segment("own-step", "own"),
        PlanSegment::Python,
    ];

    let Ok(iteration) = task.iteration(None, &plan, None, None).await else {
        panic!("the iteration halted instead of finishing");
    };

    assert_eq!(
        runs.load(Ordering::SeqCst),
        1,
        "the no-worker arm ends only the Python half: the own-scope native runs"
    );
    let result = iteration.result;
    assert_eq!(
        (result.ok, result.skipped_rest, result.error),
        (
            false,
            true,
            Some("no worker for a Python segment".to_owned())
        ),
        "the iteration failed with the no-worker error and skipped the closing Python segment"
    );
}
