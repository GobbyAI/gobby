//! Latest-turn validation evidence consumed by the stop gate.

use gobby_runtime::classifier::ValidationDetectionConfig;
use gobby_sessions::transcripts::parser::CliFormat;
use gobby_sessions::transcripts::protocol::ParseEvent;
use serde_json::Value;
use time::OffsetDateTime;

use super::validation_cover::ValidationRun;
use crate::evidence::latest_turn::TurnBoundary;
use crate::evidence::{EvidenceReadUnavailable, TranscriptEvidenceReads, TranscriptScope};

pub(super) struct TurnValidationEvidence {
    pub runs: Vec<ValidationRun>,
    pub boundary: Option<TurnBoundary>,
}

struct AssembledRun {
    run: ValidationRun,
    exit_code: Option<i64>,
}

impl AssembledRun {
    fn into_validation_run(mut self) -> Option<ValidationRun> {
        self.run.exit_code = self.exit_code.and_then(|code| i32::try_from(code).ok());
        (!self.run.categories.is_empty()).then_some(self.run)
    }
}

fn assemble_validation_runs(
    _source: CliFormat,
    _window_start: Option<OffsetDateTime>,
    _config: &ValidationDetectionConfig,
    _events: impl IntoIterator<Item = ParseEvent>,
) -> Vec<AssembledRun> {
    Vec::new()
}

pub(super) fn derive_latest_turn_evidence(
    _reads: &mut dyn TranscriptEvidenceReads,
    _scope: &TranscriptScope,
    _live_path: Option<&str>,
    _window_start: Option<OffsetDateTime>,
    _config: &ValidationDetectionConfig,
    _saved_boundary: Option<&Value>,
) -> Result<TurnValidationEvidence, EvidenceReadUnavailable> {
    Err(EvidenceReadUnavailable)
}

#[cfg(test)]
mod tests;
