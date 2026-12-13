use time::OffsetDateTime;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ValidationOutcome {
    Success,
    Failure,
    Unknown,
}

#[derive(Clone)]
pub(super) struct ValidationSegment {
    pub command: String,
    pub categories: Vec<String>,
}

#[derive(Clone)]
pub(super) struct ValidationRun {
    pub command: String,
    pub order: u64,
    pub outcome: ValidationOutcome,
    pub started_at: OffsetDateTime,
    pub categories: Vec<String>,
    pub output: Option<String>,
    pub output_truncated: bool,
    pub exit_code: Option<i32>,
    pub validation_segments: Vec<ValidationSegment>,
}
