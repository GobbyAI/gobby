//! Route a SessionStart continuation through the selected terminal owner.

use gobby_core::route_family::BoxFut;
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_workflows::event::SessionSource;

use super::WorkerHandoff;
use crate::hook_handlers::composer::provider_recovery::WakeBinding;
use crate::hook_handlers::session_start::{
    materialize::LifecycleRow,
    response::{StartEffect, native::SessionStartRuntime},
};

pub(super) struct StartContinuation<'a> {
    pub handoff: &'a dyn WorkerHandoff,
    pub worker: &'a dyn SessionStartRuntime,
}

impl SessionStartRuntime for StartContinuation<'_> {
    fn schedule_compact_continuation<'a>(&'a self, row: &'a LifecycleRow) -> StartEffect<'a> {
        Box::pin(async move {
            let identity = &row.identity;
            let binding = WakeBinding {
                session: identity.id,
                scope: HookMutationScope {
                    machine_id: identity.machine_id,
                    project_id: identity.project_id,
                },
                source: identity.source.as_str(),
                external_id: &identity.external_id,
            };
            if self.handoff.continue_native(binding).await {
                Ok(())
            } else {
                self.worker.schedule_compact_continuation(row).await
            }
        })
    }

    fn resolve_model<'a>(
        &'a self,
        source: SessionSource,
        model: &'a str,
    ) -> BoxFut<'a, Option<String>> {
        self.worker.resolve_model(source, model)
    }
}
