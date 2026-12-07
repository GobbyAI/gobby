//! Read contracts the condition helpers consume. Each owner binds them with identity taken from the
//! trusted delivery, never from helper arguments. A failed or unavailable read reaches the
//! evaluator as its [`HelperError`] and never as a default answer.

use std::future::Future;
use std::pin::Pin;

use super::HelperError;

/// A pending read: the owner's answer or its typed failure.
pub type QueryFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, HelperError>> + Send + 'a>>;

/// The session fields the helpers read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionRecord {
    pub id: String,
    pub project_id: Option<String>,
    pub parent_id: Option<String>,
    pub source: Option<String>,
    pub agent_run_id: Option<String>,
}

/// A session's installed agent definition, as resolved for that session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DefinitionRecord {
    pub enabled: bool,
    pub capabilities: Vec<String>,
    pub direct_integration_commit_paths: Vec<String>,
}

/// Session reads scoped to the delivering event's project and machine.
pub trait SessionQueries {
    /// The session a reference names, resolved within `project_id` when given; `None` when it
    /// names no session.
    fn session<'a>(
        &'a mut self,
        reference: &'a str,
        project_id: Option<&'a str>,
    ) -> QueryFuture<'a, Option<SessionRecord>>;

    /// Whether an undelivered message waits for the session.
    fn has_pending_messages<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, bool>;

    /// How many undelivered messages wait for the session.
    fn pending_message_count<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, u64>;
}

/// Agent definition reads scoped like [`SessionQueries`].
pub trait AgentDefinitions {
    /// The definition the session runs, `None` when the session or its definition is unknown.
    fn session_definition<'a>(
        &'a mut self,
        session_id: &'a str,
    ) -> QueryFuture<'a, Option<DefinitionRecord>>;
}
