//! Owner reads for the dormant native hook rule pass.

use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_sessions::model::SessionRow;
use gobby_sessions::ports::ProjectScope;
use gobby_sessions::refs::{SessionReference, resolve_session_ref};
use gobby_sessions::stop;
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use gobby_sessions::transcripts::raw_read::{TranscriptReference, TranscriptRoots};
use gobby_sessions::variables::effective_agent_role;
use gobby_tasks::detail::read_rule_task;
use gobby_tasks::refs::{ScopedRefResolution, resolve_task_reference};
use gobby_workflows::condition::helpers::sessions::HelperQueries;
use gobby_workflows::condition::rule_queries::{
    AgentRunRecord, MessageRecord, QueryFuture, SessionQueries, SessionRecord, SessionRole,
    TaskQueries, TaskRecord,
};
use gobby_workflows::condition::{Args, HelperError, HelperFuture};
use gobby_workflows::engine::PassError;
use gobby_workflows::engine::compiled::CompiledRuleSource;
use gobby_workflows::engine::pass::{
    HelperContext, HelperHost, PassDriver, PassInput, PassOutcome,
};
use gobby_workflows::evidence::{EvidenceReadUnavailable, SessionTranscript, TranscriptScope};
use gobby_workflows::seams::{CheckoutReads, NodeCheckoutBackend};
use serde_json::{Map, Value};
use uuid::Uuid;

/// Bind transcript evidence to the admitted session row.
pub fn bind_hook_transcript_evidence(
    scope: ProjectScope,
    row: &SessionRow,
    local_machine_id: Uuid,
    roots: &TranscriptRoots<'_>,
) -> Result<(TranscriptScope, SessionTranscript), EvidenceReadUnavailable> {
    if matches!(scope, ProjectScope::Confined(project_id) if project_id != row.project_id) {
        return Err(EvidenceReadUnavailable);
    }
    let transcript = row
        .transcript_path
        .as_ref()
        .ok_or(EvidenceReadUnavailable)?;
    let reference = TranscriptReference::from_session_row(row, local_machine_id, roots)
        .map_err(|_| EvidenceReadUnavailable)?;
    let scope = TranscriptScope {
        session: row.id.to_string(),
        transcript: transcript.clone(),
        provider: row.source.clone(),
    };
    let reader = SessionTranscript::new(scope.clone(), reference);
    Ok((scope, reader))
}

/// Session helper host for one pass, limited to the admitted caller's scope.
pub struct HookRuleSessionQueries<'a> {
    pool: &'a Pool,
    scope: ProjectScope,
}

impl<'a> HookRuleSessionQueries<'a> {
    pub fn new(pool: &'a Pool, scope: ProjectScope) -> Self {
        Self { pool, scope }
    }
}

impl SessionQueries for HookRuleSessionQueries<'_> {
    fn session<'a>(
        &'a mut self,
        reference: &'a str,
        project_id: Option<&'a str>,
    ) -> QueryFuture<'a, Option<SessionRecord>> {
        Box::pin(async move {
            let requested = project_id
                .map(Uuid::parse_str)
                .transpose()
                .map_err(|_| HelperError::Exception)?;
            let project = match self.scope {
                ProjectScope::Unconfined => requested,
                ProjectScope::Confined(admitted) => {
                    if requested.is_some_and(|requested| requested != admitted) {
                        return Ok(None);
                    }
                    Some(admitted)
                }
            };
            self.pool
                .transaction(None, async |txn| -> Result<_, TransactionError> {
                    let SessionReference::Found(id) =
                        resolve_session_ref(txn, reference, project).await?
                    else {
                        return Ok(None);
                    };
                    let rows = session_rows(txn, SessionSelector::SessionIds(&[id]), RowLock::None)
                        .await?;
                    // The owner resolver supports qualified references and canonical IDs.
                    // Both must still belong to this pass's effective project.
                    Ok(rows
                        .into_iter()
                        .find(|row| project.is_none_or(|project| row.project_id == project))
                        .map(|row| SessionRecord {
                            id: row.id.to_string(),
                            project_id: Some(row.project_id.to_string()),
                            parent_id: row.parent_session_id.map(|id| id.to_string()),
                            source: Some(row.source),
                            agent_run_id: row.agent_run_id.map(|id| id.to_string()),
                            agent_depth: i64::from(row.agent_depth.unwrap_or_default()),
                        }))
                })
                .await
                .map_err(|_| HelperError::Exception)
        })
    }

    fn has_pending_messages<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, bool> {
        unavailable()
    }

    fn has_pending_stop_signal<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, bool> {
        Box::pin(async move {
            let signal = match self.scope {
                ProjectScope::Unconfined => stop::get_signal(self.pool, session_id).await,
                ProjectScope::Confined(project) => {
                    stop::get_signal_scoped(self.pool, session_id, project).await
                }
            }
            .map_err(|_| HelperError::Seam)?;
            Ok(signal.is_some_and(|signal| signal.acknowledged_at.is_none()))
        })
    }

    fn pending_message_count<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, u64> {
        unavailable()
    }

    fn role<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, SessionRole> {
        Box::pin(async move {
            let session_id = Uuid::parse_str(session_id).map_err(|_| HelperError::Seam)?;
            let project_id = match self.scope {
                ProjectScope::Unconfined => None,
                ProjectScope::Confined(project) => Some(project),
            };
            effective_agent_role(self.pool, session_id, project_id)
                .await
                .map(|answer| answer.map_or(SessionRole::Unavailable, SessionRole::Admitted))
                .map_err(|_| HelperError::Seam)
        })
    }

    fn live_terminal<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<String>> {
        unavailable()
    }

    fn composer<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, String> {
        unavailable()
    }

    fn agent_run<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<AgentRunRecord>> {
        unavailable()
    }

    fn message<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<MessageRecord>> {
        unavailable()
    }

    fn project_context<'a>(
        &'a mut self,
        _: &'a str,
    ) -> QueryFuture<'a, Option<Map<String, Value>>> {
        unavailable()
    }

    fn assigned_run_checkout<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<String>> {
        unavailable()
    }

    fn predecessor_folder_readable<'a>(
        &'a mut self,
        _: &'a str,
        _: &'a str,
    ) -> QueryFuture<'a, bool> {
        unavailable()
    }
}

/// Task helper host for one pass.
pub struct HookRuleTaskQueries<'a> {
    pool: &'a Pool,
    scope: ProjectScope,
}

impl<'a> HookRuleTaskQueries<'a> {
    pub fn new(pool: &'a Pool, scope: ProjectScope) -> Self {
        Self { pool, scope }
    }
}

struct ScopedTaskHelperHost<'a> {
    delegate: &'a dyn HelperHost,
    pool: &'a Pool,
    project: Uuid,
}

impl HelperHost for ScopedTaskHelperHost<'_> {
    fn has_function(&self, name: &str) -> bool {
        self.delegate.has_function(name)
    }

    fn task_id<'a>(&'a self, reference: &'a str) -> QueryFuture<'a, Option<String>> {
        Box::pin(async move {
            HookRuleTaskQueries::new(self.pool, ProjectScope::Confined(self.project))
                .task_id(reference)
                .await
        })
    }

    fn rule_now(&self) -> Result<chrono::DateTime<chrono::Utc>, HelperError> {
        self.delegate.rule_now()
    }

    fn call<'a>(
        &'a self,
        context: HelperContext<'a>,
        name: &'a str,
        args: Args,
    ) -> HelperFuture<'a> {
        self.delegate.call(context, name, args)
    }
}

/// Evaluate the dormant hook pass with the daemon's task-query boundary.
pub async fn evaluate_hook_task_pass<S: CompiledRuleSource, B: NodeCheckoutBackend + Send>(
    pool: &Pool,
    driver: &PassDriver,
    source: &S,
    input: &PassInput<'_>,
    reads: &mut CheckoutReads<'_, B>,
    session_queries: Option<&mut (dyn HelperQueries + Send)>,
) -> Result<PassOutcome, PassError> {
    let Some(project) = input.project_id else {
        return driver
            .evaluate(source, input, reads, session_queries, None)
            .await;
    };
    let host = ScopedTaskHelperHost {
        delegate: input.host,
        pool,
        project,
    };
    let input = PassInput {
        host: &host,
        ..*input
    };
    let mut task_queries = HookRuleTaskQueries::new(pool, ProjectScope::Confined(project));
    driver
        .evaluate(
            source,
            &input,
            reads,
            session_queries,
            Some(&mut task_queries),
        )
        .await
}

impl TaskQueries for HookRuleTaskQueries<'_> {
    fn task_id<'a>(&'a mut self, reference: &'a str) -> QueryFuture<'a, Option<String>> {
        Box::pin(async move {
            let ProjectScope::Confined(project) = self.scope else {
                return Ok(None);
            };
            // Reject malformed UUID candidates before the owner resolver's SQL cast.
            if !reference.contains('#')
                && reference.split('-').count() == 5
                && Uuid::parse_str(reference).is_err()
            {
                return Ok(None);
            }
            let client = self.pool.get().await.map_err(|_| HelperError::Seam)?;
            let resolved = resolve_task_reference(&client, reference, &project.to_string())
                .await
                .map_err(|_| HelperError::Seam)?;
            Ok(match resolved {
                ScopedRefResolution::Found(id) => Some(id),
                ScopedRefResolution::NotFound
                | ScopedRefResolution::OutsideProject
                | ScopedRefResolution::Ambiguous(_) => None,
            })
        })
    }

    fn task<'a>(&'a mut self, reference: &'a str) -> QueryFuture<'a, Option<TaskRecord>> {
        Box::pin(async move {
            let project = match self.scope {
                ProjectScope::Unconfined => None,
                ProjectScope::Confined(project) => Some(project),
            };
            let client = self.pool.get().await.map_err(|_| HelperError::Seam)?;
            let task = read_rule_task(&client, reference, project)
                .await
                .map_err(|_| HelperError::Seam)?;
            Ok(task.map(|task| TaskRecord {
                has_linked_commits: task.has_linked_commits,
                projected_state: task.projected_state,
                task_type: task.task_type,
                labels: task.labels,
            }))
        })
    }

    fn label_update_allowed<'a>(&'a mut self, _: &'a str, _: &'a str) -> QueryFuture<'a, bool> {
        // Refuse until the owning managed-team authority read is available.
        Box::pin(async { Ok(false) })
    }
}

fn unavailable<'a, T>() -> QueryFuture<'a, T> {
    Box::pin(async { Err(HelperError::UnavailableReader) })
}
