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
    _status: ExpansionStatus,
    _file: PlanFileState,
) -> Result<PublicationAction, &'static str> {
    Err("publication has not been prepared")
}

#[cfg(test)]
mod tests;
