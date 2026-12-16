//! hooks.py:651-681: the commit-review facts, which Python builds before the observers run
//! (hooks.py:687) and once per event, so the block-only replay reads the same answers.
//!
//! Before a tool, the three review fields come from the commit or fast-forward the call runs
//! (code_review_scope.py:399); they need the admitted project path but no session. After a tool,
//! the landing value classifies a merge of another session's managed branch
//! (code_review_freshness.py:125); it needs a session and a project but no path. Without lent
//! reads, or past those gates, every name keeps its conservative default (core.py:336-340).

use serde_json::{Map, Value};

use crate::engine::driver::PassProject;
use crate::engine::facts::commit_review::{CommitReviewInput, inspect_commit_review_scope};
use crate::engine::facts::is_foreign_landing_merge;
use crate::engine::native_driver::{LifecycleContext, PassRunner};
use crate::engine::observers::shell_command;
use crate::event::HookEventType;

pub(super) async fn supply(
    context: &LifecycleContext<'_>,
    pass: &mut dyn PassRunner,
) -> Map<String, Value> {
    let mut facts = Map::new();
    let event = context.event;
    let Some((reads, project_path)) = pass.fact_reads() else {
        return facts;
    };
    let command = Value::from(shell_command(&event.data));
    let project_id = match context.project {
        PassProject::Project(id) => Some(id.to_string()),
        PassProject::GlobalOnly => None,
    };
    let session_id = context.session_id.map(|id| id.to_string());
    match event.event_type {
        HookEventType::BeforeTool => {
            let Some(project_path) = project_path else {
                return facts;
            };
            let scope = inspect_commit_review_scope(
                reads,
                CommitReviewInput {
                    command: &command,
                    cwd: event.cwd.as_deref(),
                    project_path,
                    project_id: project_id.as_deref(),
                    session_id: session_id.as_deref(),
                    variables: Some(context.variables),
                    integration_branch: None,
                    base_merge: context.base_merge_git_step,
                },
            )
            .await;
            facts.insert(
                "commit_has_reviewable_paths".into(),
                scope.has_reviewable_paths.into(),
            );
            facts.insert(
                "commit_records_only_plan_paths".into(),
                scope.records_only_plan_paths.into(),
            );
            facts.insert(
                "session_owned_reviewable_paths".into(),
                scope.session_owned_reviewable_paths.into(),
            );
        }
        HookEventType::AfterTool => {
            if let (Some(session_id), Some(project_id)) = (session_id, project_id) {
                let foreign =
                    is_foreign_landing_merge(reads, &command, &session_id, &project_id).await;
                facts.insert("foreign_landing_merge".into(), foreign.into());
            }
        }
        _ => {}
    }
    facts
}
