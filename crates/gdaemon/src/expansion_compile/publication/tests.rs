use gobby_plans::expansion_runs::ExpansionStatus;

use super::{PlanFileState, PublicationAction, publication_action};

#[test]
fn running_prepare_publishes_original_or_finishes_existing_candidate() {
    assert_eq!(
        publication_action(ExpansionStatus::Running, PlanFileState::Original),
        Ok(PublicationAction::PublishAndCompile)
    );
    assert_eq!(
        publication_action(ExpansionStatus::Running, PlanFileState::Candidate),
        Ok(PublicationAction::CompilePublished)
    );
}

#[test]
fn terminal_prepare_abandons_original_or_reconciles_existing_candidate() {
    for status in [ExpansionStatus::Cancelled, ExpansionStatus::Failed] {
        assert_eq!(
            publication_action(status, PlanFileState::Original),
            Ok(PublicationAction::Abandon)
        );
        assert_eq!(
            publication_action(status, PlanFileState::Candidate),
            Ok(PublicationAction::ReconcilePublished)
        );
    }
}

#[test]
fn mismatched_bytes_and_unexpected_run_states_refuse_publication() {
    for status in [
        ExpansionStatus::Running,
        ExpansionStatus::Failed,
        ExpansionStatus::Cancelled,
    ] {
        assert!(publication_action(status, PlanFileState::Changed).is_err());
    }
    for status in [
        ExpansionStatus::Pending,
        ExpansionStatus::Compiled,
        ExpansionStatus::Applying,
        ExpansionStatus::Completed,
    ] {
        assert!(publication_action(status, PlanFileState::Original).is_err());
        assert!(publication_action(status, PlanFileState::Candidate).is_err());
    }
}
