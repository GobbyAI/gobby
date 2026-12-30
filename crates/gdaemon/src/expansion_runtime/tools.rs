//! The dormant tools that start, resume and cancel expansion runs over [`ExpansionRuntime`]
//! (`mcp_proxy/tools/tasks/_expansion_registry.py`).

use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_plans::expansion_runs::ExpansionRun;
use gobby_tasks::closure::ClosureEvaluator;
use gobby_tasks::mcp::{
    ExpansionRuns, Fragment, Resumed, RunRefusal, StartRun, Started, expansion_run_fragment,
};
use uuid::Uuid;

use super::{ExpansionRuntime, ExpansionRuntimeError, StartExpansion};

/// The candidate's fragments, separate from the production registry until activation.
/// `evaluator` closes the parents a reset leaves without children, and `machine` is the
/// machine whose checkout a registered plan is compared in.
pub fn candidate_fragments(
    pool: Arc<Pool>,
    runtime: ExpansionRuntime,
    evaluator: Arc<dyn ClosureEvaluator>,
    machine: Uuid,
) -> Vec<Fragment> {
    let runs = Arc::new(RuntimeRuns { runtime, evaluator });
    vec![expansion_run_fragment(pool, runs, machine)]
}

struct RuntimeRuns {
    runtime: ExpansionRuntime,
    evaluator: Arc<dyn ClosureEvaluator>,
}

impl From<ExpansionRuntimeError> for RunRefusal {
    fn from(error: ExpansionRuntimeError) -> Self {
        match error {
            ExpansionRuntimeError::RunNotFound => Self::Missing,
            other => Self::Refused(other.to_string()),
        }
    }
}

impl ExpansionRuns for RuntimeRuns {
    fn start(&self, request: StartRun) -> BoxFut<'_, Result<Started, RunRefusal>> {
        Box::pin(async move {
            let reset = request.reset_output.then(|| Arc::clone(&self.evaluator));
            let start = StartExpansion {
                parent_task_id: request.task,
                plan_file: request.plan_file,
                auto_apply: request.auto_apply,
                subscribe_caller: request.subscribe_caller,
                force_new: request.force_new,
                provider: request.provider,
                model: request.model,
            };
            let (run, reused) = self
                .runtime
                .start_reporting(request.session, Some(request.project), start, reset)
                .await?;
            Ok(Started { run, reused })
        })
    }

    fn resume(&self, session: Uuid, run: Uuid) -> BoxFut<'_, Result<Resumed, RunRefusal>> {
        Box::pin(async move {
            let (run, busy) = self.runtime.resume_reporting(session, run).await?;
            Ok(Resumed { run, busy })
        })
    }

    fn cancel(&self, run: Uuid) -> BoxFut<'_, Result<ExpansionRun, RunRefusal>> {
        Box::pin(async move { Ok(self.runtime.cancel(run).await?) })
    }
}
