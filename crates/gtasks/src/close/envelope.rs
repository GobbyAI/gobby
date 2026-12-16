//! The explicit close entry point shared by preview and finalization.

use std::path::Path;

use gobby_core::family::FramePublisher;
use gobby_core::postgres_pool::Pool;
use serde_json::Map;

use super::{CloseRefusal, CloseRequest, Closed, PreparedClosure, close_task, prepare_closure};
use crate::closure::ClosureEvaluator;

/// Close input after the front door resolves the task and authenticated caller.
pub struct CloseEnvelope<'a> {
    pub task_id: &'a str,
    pub session_id: Option<&'a str>,
    pub machine_id: &'a str,
    pub reason: &'a str,
    pub commit_sha: Option<&'a str>,
    pub project_path: Option<&'a Path>,
    pub superseded_by: Option<&'a str>,
    pub expected_closure_revision: Option<&'a str>,
}

impl CloseEnvelope<'_> {
    fn request(&self) -> CloseRequest {
        CloseRequest {
            task_id: self.task_id.to_owned(),
            session_id: self.session_id.map(str::to_owned),
            reason: self.reason.to_owned(),
            facts: Map::new(),
            prospective_commits: None,
            expected_closure_revision: self.expected_closure_revision.map(str::to_owned),
        }
    }
}

/// Capture the effective inputs of a close without mutating the task.
pub async fn prepare_close_envelope(
    pool: &Pool,
    envelope: &CloseEnvelope<'_>,
) -> Result<PreparedClosure, CloseRefusal> {
    prepare_closure(pool, &envelope.request()).await
}

/// Evaluate and commit an admitted explicit close.
pub async fn finalize_close_envelope(
    pool: &Pool,
    envelope: &CloseEnvelope<'_>,
    evaluator: &dyn ClosureEvaluator,
    _publisher: Option<&dyn FramePublisher>,
) -> Result<Closed, CloseRefusal> {
    close_task(pool, &envelope.request(), evaluator).await
}
