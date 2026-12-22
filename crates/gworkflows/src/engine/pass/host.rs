//! What the caller binds for the pass: the helper host, the event view its helpers read, and the
//! checkout helpers lent to a step handler.

use serde_json::{Map, Value as Json};
use uuid::Uuid;

use crate::condition::rule_queries::QueryFuture;
use crate::condition::value::Value;
use crate::condition::{Args, HelperError, HelperFuture};
use crate::engine::external_commands::RunCommandScope;
use crate::engine::mcp_injection_cache::InlineMcp;

/// What a bound helper may read of the event under evaluation. It implements no `Debug`:
/// variables and event data can hold text that must not reach a log.
#[derive(Clone, Copy)]
pub struct HelperContext<'a> {
    /// The running variables, with the writes of the rules already applied in this pass.
    pub variables: &'a Map<String, Json>,
    pub data: &'a Map<String, Json>,
    pub metadata: &'a Map<String, Json>,
    /// The first of `tool_input` and `arguments` that carries anything, when it is an object
    /// (`tool_input or arguments`, as rule conditions read it).
    pub tool_input: Option<&'a Map<String, Json>>,
    /// The caller's verified checkout path ([`super::PassInput::project_path`]).
    pub project_path: Option<&'a str>,
    /// The facts computed before the pass; `None` in a step handler's condition.
    pub facts: Option<&'a Map<String, Json>>,
}

/// Helpers the caller binds: everything the pass itself does not answer.
pub trait HelperHost: Send + Sync {
    fn has_function(&self, name: &str) -> bool;
    fn task_id<'a>(&'a self, _reference: &'a str) -> QueryFuture<'a, Option<String>> {
        Box::pin(async { Err(HelperError::Seam) })
    }

    /// Supplies the current UTC instant for rule evaluation.
    fn rule_now(&self) -> Result<chrono::DateTime<chrono::Utc>, HelperError>;

    /// A name the host does not bind must fail, never answer a default.
    fn call<'a>(
        &'a self,
        context: HelperContext<'a>,
        name: &'a str,
        args: Args,
    ) -> HelperFuture<'a>;

    /// The event's `run_command` port; `None` applies no command.
    fn run_commands(&self) -> Option<&RunCommandScope> {
        None
    }

    /// The inline `mcp_call` port. Without one every call is deferred to the caller.
    fn inline_mcp(&self) -> Option<&dyn InlineMcp> {
        None
    }
}

/// The helpers that read the delivery's checkout, lent to a step handler's `when`.
pub trait CheckoutHelpers: Send {
    /// `project_id` is the project the caller verified, and `variables` the handler's, with the
    /// writes so far.
    fn call(
        &mut self,
        project_id: Option<Uuid>,
        project_path: Option<&str>,
        variables: &Map<String, Json>,
        name: &str,
        args: Args,
    ) -> Result<Value, HelperError>;
}
