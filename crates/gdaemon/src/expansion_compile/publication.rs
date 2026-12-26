use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_plans::expansion_runs::{ExpansionRun, ExpansionStatus};
use gobby_plans::guarded_files::PlanFolder;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[derive(Deserialize, Serialize)]
struct PreparedPlan {
    registry_id: Uuid,
    plan_path: String,
    original_hash: String,
    candidate: String,
    compiled_spec: Value,
    compile_validation: Value,
    expansion_qa: Value,
}

async fn finish_prepared_plan(
    _pool: &Pool,
    _fence: FenceCapture,
    _folder: PlanFolder,
    _run_id: Uuid,
) -> anyhow::Result<ExpansionRun> {
    anyhow::bail!("prepared plan publication is unavailable")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PlanFileState {
    Original,
    Candidate,
    Changed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PublicationAction {
    PublishAndCompile,
    CompilePublished,
    Abandon,
    ReconcilePublished,
}

fn publication_action(
    status: ExpansionStatus,
    file: PlanFileState,
) -> Result<PublicationAction, &'static str> {
    use ExpansionStatus::{Cancelled, Failed, Running};
    use PlanFileState::{Candidate, Changed, Original};
    use PublicationAction::{Abandon, CompilePublished, PublishAndCompile, ReconcilePublished};

    match (status, file) {
        (Running, Original) => Ok(PublishAndCompile),
        (Running, Candidate) => Ok(CompilePublished),
        (Cancelled | Failed, Original) => Ok(Abandon),
        (Cancelled | Failed, Candidate) => Ok(ReconcilePublished),
        (_, Changed) => Err("plan file changed after compile preparation"),
        _ => Err("run status does not admit prepared compile publication"),
    }
}

#[cfg(test)]
mod postgres_tests;
#[cfg(test)]
mod tests;
