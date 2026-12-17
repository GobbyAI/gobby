use gobby_ingress::seams::HandlerError;
use gobby_terminals::composer_ledger::ComposerLedger;
use tokio::sync::{Mutex, Notify};
use uuid::Uuid;

use super::ProcessObservation;

/// Compare the controlling terminals from two live OS observations.
pub fn shares_controlling_tty(_cli: &ProcessObservation, _shell: &ProcessObservation) -> bool {
    false
}

#[derive(Clone, Copy)]
pub struct BoundComposer {
    pub id: Uuid,
    pub native: bool,
}

#[derive(Clone, Copy)]
pub enum SubmitStep {
    Adopt,
    Record,
}

/// `record` rechecks the bound row and performs the requested ledger mutation
/// while that binding is locked. Returns false if the binding is gone.
pub async fn clear_submit(
    _ledger: &Mutex<ComposerLedger>,
    _input_changed: &Notify,
    _terminal: Option<BoundComposer>,
    _record: impl AsyncFn(SubmitStep) -> Result<bool, HandlerError>,
) -> Result<(), HandlerError> {
    Ok(())
}
