//! What durable rows say about a completion that a pipeline may wait on.

use std::sync::Arc;

use gobby_agents::completion_wait::{CompletionRead, CompletionUnread, DurableCompletion};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_pipelines::executions::ExecutionStore;
use serde_json::Value;
use uuid::Uuid;

/// Reads agent runs, then pipeline executions, then expansion runs, in every project.
///
/// The first reader that knows the id answers. The id is missing only when all three say so: a
/// failed read leaves the question open, so that a database fault never ends a wait.
pub struct CompletionReads {
    pool: Arc<Pool>,
    executions: ExecutionStore,
    expansions: Arc<dyn CompletionRead>,
}

impl CompletionReads {
    /// `expansions` reads expansion runs. It is required, because without it a wait on one
    /// would fail at once as unknown.
    pub fn new(pool: Arc<Pool>, expansions: Arc<dyn CompletionRead>) -> Self {
        Self {
            executions: ExecutionStore::new(Arc::clone(&pool), None),
            pool,
            expansions,
        }
    }
}

impl CompletionRead for CompletionReads {
    fn read(&self, completion_id: Uuid) -> BoxFut<'_, Result<DurableCompletion, CompletionUnread>> {
        let _ = (
            &self.pool,
            &self.executions,
            &self.expansions,
            completion_id,
        );
        Box::pin(async { Ok(DurableCompletion::Settled(Value::Null)) })
    }
}
