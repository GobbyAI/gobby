//! Lands a linked candidate of a task into its main checkout
//! (`src/gobby/tasks/land_commit.py::land_candidate`).

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use gobby_core::daemon_git::DaemonGit;
use gobby_core::family::FramePublisher;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::closure::ClosureEvaluator;

/// What a landing changed in the main checkout.
#[derive(Debug, Clone, Copy)]
pub struct LandedPaths<'a> {
    pub checkout: &'a Path,
    pub project: Uuid,
    pub commit: &'a str,
    pub paths: &'a BTreeSet<String>,
}

/// Re-indexes landed paths. A landing is done before this runs, so a failure is the owner's to
/// log and retry (`_refresh_index`).
pub trait LandedIndex: Send + Sync {
    fn refresh<'a>(&'a self, landed: LandedPaths<'a>) -> BoxFut<'a, ()>;
}

/// The message was not stored, or its commit was not observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageNotStored;

/// Stores one landing message without waking its recipient
/// (`InterSessionMessageManager.create_message`).
pub trait LandingMessages: Send + Sync {
    fn store<'a>(
        &'a self,
        from: Uuid,
        to: Uuid,
        content: &'a str,
    ) -> BoxFut<'a, Result<(), MessageNotStored>>;
}

/// Local daemon dependencies for the dormant `land_commit` candidate.
pub struct LandCandidateServices {
    pub git: Arc<DaemonGit>,
    pub machine: Uuid,
    pub evaluator: Arc<dyn ClosureEvaluator>,
    pub index: Arc<dyn LandedIndex>,
    pub messages: Arc<dyn LandingMessages>,
    pub publisher: Option<Arc<dyn FramePublisher>>,
}

/// The verified call: its session and project, and the arguments as given.
pub(crate) struct LandRequest {
    pub session: Uuid,
    pub project: Uuid,
    pub task: String,
    pub commit: String,
}

pub(crate) async fn land_commit(
    _pool: &Pool,
    _services: &LandCandidateServices,
    _request: LandRequest,
) -> Value {
    json!({"landed": false, "error": "not_implemented"})
}
