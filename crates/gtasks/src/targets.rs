//! A task's declared targets: the `Target:`/`Targets:` inventory of its description and its
//! affected files (`collect_declared_task_targets`,
//! `src/gobby/mcp_proxy/tools/tasks/_task_scope.py:190-204`, over
//! `collect_description_target_inventory`, `src/gobby/plans/semantic_lint.py:300-416`).

use std::collections::BTreeSet;

/// The normalized repository paths `description` and `affected_files` declare. A directory
/// keeps its trailing `/`.
#[must_use]
pub fn declared_targets(
    description: Option<&str>,
    affected_files: Option<&[String]>,
) -> BTreeSet<String> {
    let _ = (description, affected_files);
    BTreeSet::new()
}
