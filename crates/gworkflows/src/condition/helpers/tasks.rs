use crate::condition::rule_queries::TaskQueries;
use crate::condition::value::Value;
use crate::condition::{Args, HelperError};

/// Dispatch a task rule helper, or return `None` for names outside this family.
pub async fn call_task_helper(
    _queries: &mut (impl TaskQueries + ?Sized),
    _name: &str,
    _args: &Args,
) -> Option<Result<Value, HelperError>> {
    None
}

#[cfg(test)]
#[path = "tasks/tests.rs"]
mod tests;
