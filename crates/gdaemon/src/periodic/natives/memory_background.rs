use std::{io, sync::Arc};

use gobby_core::family::FamilyContext;
use gobby_core::periodic::{NativeContext, NativeFuture, NativeOutcome, NativeStep, NativeStop};
use gobby_memory::background::{RECONCILE_INTERVAL, run_graph_queue, run_reconcile};
use gobby_memory::graph::GraphQueue;

use crate::periodic::run_lease::RunLease;

pub(super) const RECONCILE: &str = "memory-reconcile";
pub(super) const GRAPH_QUEUE: &str = "graph-queue";

pub(super) fn reconcile(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    let (family, lease) = authority(context)?;
    Ok(Arc::new(BackgroundStep {
        family,
        lease,
        pass: Pass::Reconcile,
    }))
}

pub(super) fn graph_queue(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    let (family, lease) = authority(context)?;
    let queue = GraphQueue::from_context(&family).ok_or_else(|| {
        io::Error::other("Graph queue requires a serve pool and maintenance coordination")
    })?;
    Ok(Arc::new(BackgroundStep {
        family,
        lease,
        pass: Pass::GraphQueue(Arc::new(queue)),
    }))
}

fn authority(context: &NativeContext<'_>) -> io::Result<(FamilyContext, RunLease)> {
    let family = context
        .family
        .ok_or_else(|| io::Error::other("Memory background steps require a family context"))?;
    let pool = family
        .serve_pool()
        .ok_or_else(|| io::Error::other("Memory background steps require a serve pool"))?;
    let lease = context
        .fence
        .and_then(|fence| RunLease::new(pool, fence))
        .ok_or_else(|| io::Error::other("Memory background steps require an armed lease"))?;
    Ok((family.clone(), lease))
}

#[derive(Clone)]
enum Pass {
    Reconcile,
    GraphQueue(Arc<GraphQueue>),
}

struct BackgroundStep {
    family: FamilyContext,
    lease: RunLease,
    pass: Pass,
}

impl NativeStep for BackgroundStep {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        let family = self.family.clone();
        let lease = self.lease.clone();
        let pass = self.pass.clone();
        Box::pin(async move {
            let mut outcome = NativeOutcome {
                ok: true,
                error: None,
                next_delay: None,
                count: None,
            };
            if *stop.0.borrow() {
                return outcome;
            }
            lease
                .run(async move {
                    match pass {
                        Pass::Reconcile => {
                            outcome.next_delay = run_reconcile(&family, None)
                                .await
                                .filter(|delay| *delay < RECONCILE_INTERVAL);
                        }
                        Pass::GraphQueue(queue) => match run_graph_queue(&family, &queue).await {
                            Ok(count) => outcome.count = Some(count as u64),
                            Err(error) => {
                                outcome.ok = false;
                                outcome.error = Some(error.to_owned());
                            }
                        },
                    }
                    outcome
                })
                .await
        })
    }
}
