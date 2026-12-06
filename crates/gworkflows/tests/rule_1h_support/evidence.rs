use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvidenceCase {
    NoticeFields,
    ParseReceipt,
    ResolveNotice,
    Outcome,
    Denial,
    Output,
    RecoveredOutput,
    RunnerReport,
    Wrapper,
    SnapshotSuffix,
    SnapshotCache,
    OpenToolError,
    RecoveryCredit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    Unavailable,
    ReadUnavailable,
    ScopeDenied,
    PendingRecovery { boundary: u64 },
}

#[derive(Debug, PartialEq)]
pub enum Invocation {
    ReverseRows(Value),
    ReadSuffix(Value),
}

pub type Outcome = Result<Value, Failure>;
pub type Reader<'a> = &'a mut dyn FnMut(Invocation) -> Outcome;

// Green binds these cases to evidence exports and adapts the scripted reads
// to the owner seams. This red driver never supplies an evidence result.
pub fn run(_case: EvidenceCase, _input: Value, _read: Reader<'_>) -> Outcome {
    Err(Failure::Unavailable)
}
