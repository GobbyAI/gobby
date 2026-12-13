//! Whether transcript evidence may earn credit while project recovery is pending.
//!
//! D63 (docs/port/record.md, D63) makes every native project policy reader, the stop gate's
//! verification commands and transcript evidence among them, refuse pending recovery
//! evidence rather than read a candidate that SQL has not committed. Python has no
//! counterpart: its consumers do not take the guard. The refusal is total: a candidate that
//! would otherwise qualify is refused too, including one that completed after the stop
//! boundary, so no candidate attribute enters the decision.

use super::EvidenceRefusal;

/// The project's recovery state as the evaluation's metadata guard reported it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryState {
    /// No interrupted update is pending; evidence may earn credit.
    Clear,
    /// An interrupted update is pending; `boundary` is the stop boundary the refusal names.
    Pending { boundary: u64 },
}

/// Admit evidence credit, or refuse it while recovery is pending (D63).
pub fn credit_candidate(recovery: RecoveryState) -> Result<(), EvidenceRefusal> {
    match recovery {
        RecoveryState::Clear => Ok(()),
        RecoveryState::Pending { boundary } => Err(EvidenceRefusal::PendingRecovery { boundary }),
    }
}
