use gobby_plans::expansion_runs::ExpansionStatus;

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
mod tests;
