//! Owner reads for the dormant native hook rule pass.

use std::fs::OpenOptions;
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_agents::runs::store::HubRuns;
use gobby_agents::runs::{RunReadError, RunRowRead};
use gobby_core::deployment::resolve_user_path;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_sessions::model::SessionRow;
use gobby_sessions::ports::ProjectScope;
use gobby_sessions::refs::{SessionReference, resolve_session_ref};
use gobby_sessions::stop;
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use gobby_sessions::transcripts::raw_read::{TranscriptReference, TranscriptRoots};
use gobby_sessions::variables::{effective_agent_role, effective_agent_role_in};
use gobby_tasks::detail::{read_rule_task, read_rule_task_in};
use gobby_tasks::refs::{ScopedRefResolution, resolve_task_reference, resolve_task_reference_with};
use gobby_templates::read_named_agent_definition_in;
use gobby_terminals::composer_ledger::{ComposerLedger, ComposerRead};
use gobby_workflows::condition::helpers::sessions::HelperQueries;
use gobby_workflows::condition::rule_queries::{
    AgentDefinitions, AgentRunRecord, DefinitionRecord, InvalidDefinition, MessageRecord,
    QueryFuture, SessionQueries, SessionRecord, SessionRole, TaskQueries, TaskRecord,
};
use gobby_workflows::condition::{Args, HelperError, HelperFuture};
use gobby_workflows::engine::PassError;
use gobby_workflows::engine::compiled::CompiledRuleSource;
use gobby_workflows::engine::hub_enforcement::{SessionHelperReads, TaskHelperReads};
use gobby_workflows::engine::pass::{
    HelperContext, HelperHost, PassDriver, PassInput, PassOutcome,
};
use gobby_workflows::evidence::{EvidenceReadUnavailable, SessionTranscript, TranscriptScope};
use gobby_workflows::seams::{CheckoutReads, NodeCheckoutBackend};
use serde_json::{Map, Value};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::hook_definition_reads::{NameSource, record};

mod reads;
#[cfg(test)]
mod tests;

pub(crate) use reads::enclosing_project;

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

/// The hub host whose checkouts and session folders the path reads answer for. Without one those
/// reads have no filesystem to ask and stay unavailable.
#[derive(Clone, Debug)]
pub struct HookRuleHost {
    /// The hub's machine id.
    pub machine: Uuid,
    /// `<gobby_home>/agents_workspaces`.
    pub workspaces: PathBuf,
}

/// Session helper host for one pass, limited to the admitted caller's scope.
pub struct HookRuleSessionQueries<'a> {
    pool: &'a Pool,
    scope: ProjectScope,
    local_project_context: bool,
    composer: Option<&'a Mutex<ComposerLedger>>,
    host: Option<HookRuleHost>,
}

impl<'a> HookRuleSessionQueries<'a> {
    pub fn new(pool: &'a Pool, scope: ProjectScope) -> Self {
        Self {
            pool,
            scope,
            local_project_context: false,
            composer: None,
            host: None,
        }
    }

    /// Lend the ledger the composer states are read from. Without it they answer unavailable,
    /// where Python's unbound ledger answers `unknown`: here another process owns the terminals,
    /// so the rule must refuse instead of judging a state nobody read.
    pub(crate) fn with_composer(mut self, ledger: Option<&'a Mutex<ComposerLedger>>) -> Self {
        self.composer = ledger;
        self
    }

    /// The session `reference` names from the requested project within this pass's scope.
    /// `any_project` answers a session of another project too.
    async fn find(
        &self,
        reference: &str,
        project_id: Option<&str>,
        any_project: bool,
    ) -> Result<Option<SessionRecord>, HelperError> {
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
            .transaction(None, async |txn| {
                if !any_project {
                    return scoped_session(txn, reference, project).await;
                }
                match resolve_session_ref(txn, reference, project).await? {
                    SessionReference::Found(id) => session_record(txn, id, None).await,
                    _ => Ok(None),
                }
            })
            .await
            .map_err(|_| HelperError::Exception)
    }

    /// Allow project paths only after admitting the caller as local to this host.
    pub fn with_local_project_context(mut self, admitted: bool) -> Self {
        self.local_project_context = admitted;
        self
    }

    /// Answers the checkout and session folder reads on `host`.
    pub fn with_host(mut self, host: impl Into<Option<HookRuleHost>>) -> Self {
        self.host = host.into();
        self
    }
}

/// One of the shared `reads` in a transaction of its own.
macro_rules! pooled {
    ($pool:expr, $read:ident, $($arg:expr),+) => {{
        let pool = $pool;
        Box::pin(async move {
            pool.transaction(None, async |txn| {
                Ok::<_, TransactionError>(reads::$read(txn, $($arg),+).await)
            })
            .await
            .map_err(|_| HelperError::Seam)?
        })
    }};
}

/// The session `reference` names in `project`, or in any project when that is `None`.
async fn scoped_session(
    txn: &Transaction<'_>,
    reference: &str,
    project: Option<Uuid>,
) -> Result<Option<SessionRecord>, TransactionError> {
    let SessionReference::Found(id) = resolve_session_ref(txn, reference, project).await? else {
        return Ok(None);
    };
    session_record(txn, id, project).await
}

/// The session `id`, if it belongs to `project`, or to any project when that is `None`.
async fn session_record(
    txn: &Transaction<'_>,
    id: Uuid,
    project: Option<Uuid>,
) -> Result<Option<SessionRecord>, TransactionError> {
    let rows = session_rows(txn, SessionSelector::SessionIds(&[id]), RowLock::None).await?;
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
}

impl SessionQueries for HookRuleSessionQueries<'_> {
    fn session<'a>(
        &'a mut self,
        reference: &'a str,
        project_id: Option<&'a str>,
    ) -> QueryFuture<'a, Option<SessionRecord>> {
        Box::pin(self.find(reference, project_id, false))
    }

    fn named_session<'a>(
        &'a mut self,
        reference: &'a str,
        project_id: Option<&'a str>,
    ) -> QueryFuture<'a, Option<SessionRecord>> {
        Box::pin(self.find(reference, project_id, true))
    }

    fn has_pending_messages<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, bool> {
        pooled!(self.pool, has_pending_messages, session_id)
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

    fn pending_message_count<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, u64> {
        pooled!(self.pool, pending_message_count, session_id)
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

    /// `session_id` is an answer of this host, which may name another project's session.
    #[cfg(unix)]
    fn live_terminal<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, Option<String>> {
        Box::pin(async move {
            let id = Uuid::parse_str(session_id).map_err(|_| HelperError::Exception)?;
            let row = self
                .pool
                .transaction(None, async |txn| {
                    session_rows(txn, SessionSelector::SessionIds(&[id]), RowLock::None).await
                })
                .await
                .map_err(|_: TransactionError| HelperError::Exception)?
                .pop();
            let Some(row) = row else {
                return Ok(None);
            };
            let terminal = crate::terminal_tools::terminal_for_session(
                self.pool,
                session_id,
                Some(row.project_id),
                &row.session_type,
                row.terminal_context.as_ref(),
                true,
            )
            .await
            .map_err(|_| HelperError::Exception)?;
            Ok(terminal.map(|terminal| terminal.id.to_string()))
        })
    }

    #[cfg(not(unix))]
    fn live_terminal<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<String>> {
        unavailable()
    }

    fn composer<'a>(&'a mut self, terminal_id: &'a str) -> QueryFuture<'a, String> {
        let Some(ledger) = self.composer else {
            return unavailable();
        };
        Box::pin(async move {
            let state = match ledger.lock().await.read_for_delivery(terminal_id) {
                ComposerRead::Empty => "empty",
                ComposerRead::Draft { .. } => "draft",
                ComposerRead::Held { .. } => "held",
                ComposerRead::Blocked(_) => "unknown",
            };
            Ok(state.to_owned())
        })
    }

    fn agent_run<'a>(&'a mut self, run_id: &'a str) -> QueryFuture<'a, Option<AgentRunRecord>> {
        Box::pin(async move {
            let id = Uuid::parse_str(run_id).map_err(|_| HelperError::Exception)?;
            self.pool
                .read_snapshot(async |tx| {
                    let Some(run) = HubRuns.run_row(tx, id).await? else {
                        return Ok::<_, RunReadError>(None);
                    };
                    if let ProjectScope::Confined(project) = self.scope {
                        let Some(child) = run.child_session_id else {
                            return Ok(None);
                        };
                        if session_record(tx, child, Some(project)).await?.is_none() {
                            return Ok(None);
                        }
                    }
                    Ok(Some(AgentRunRecord {
                        agent_name: run.agent_name,
                        child_session_id: run.child_session_id.map(|id| id.to_string()),
                    }))
                })
                .await
                .map_err(|_| HelperError::Exception)
        })
    }

    fn message<'a>(&'a mut self, message_id: &'a str) -> QueryFuture<'a, Option<MessageRecord>> {
        pooled!(self.pool, message, message_id)
    }

    fn project_context<'a>(
        &'a mut self,
        path: &'a str,
    ) -> QueryFuture<'a, Option<Map<String, Value>>> {
        if !self.local_project_context {
            return unavailable();
        }
        let path = path.to_owned();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || local_project_context(Path::new(&path)))
                .await
                .map_err(|_| HelperError::Exception)?
        })
    }

    fn assigned_run_checkout<'a>(
        &'a mut self,
        session_id: &'a str,
    ) -> QueryFuture<'a, Option<String>> {
        let Some(host) = &self.host else {
            return unavailable();
        };
        pooled!(self.pool, assigned_run_checkout, session_id, host)
    }

    fn predecessor_folder_readable<'a>(
        &'a mut self,
        caller: &'a str,
        folder: &'a str,
    ) -> QueryFuture<'a, bool> {
        let Some(host) = &self.host else {
            return unavailable();
        };
        pooled!(self.pool, predecessor_folder_readable, caller, folder, host)
    }
}

fn local_project_context(path: &Path) -> Result<Option<Map<String, Value>>, HelperError> {
    let resolved = resolve_user_path(path);
    let Some(root) = resolved
        .ancestors()
        .find(|root| root.join(".gobby/project.json").exists())
    else {
        return Ok(None);
    };
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);
    let Ok(file) = options.open(root.join(".gobby/project.json")) else {
        return Ok(None);
    };
    let Ok(metadata) = file.metadata() else {
        return Ok(None);
    };
    if !metadata.is_file() {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    // Read the opened file's observed length even if another process keeps appending.
    if file.take(metadata.len()).read_to_end(&mut bytes).is_err() {
        return Ok(None);
    }
    // Python propagates decoding errors before spawn project selection can use the parent.
    let contents = std::str::from_utf8(&bytes).map_err(|_| HelperError::Exception)?;
    let Ok(context) = serde_json::from_str::<Map<String, Value>>(contents) else {
        return Ok(None);
    };
    Ok(Some(reads::project_context_fields(root, context)))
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
            if malformed_uuid(reference) {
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
}

/// Reject malformed UUID candidates before the owner resolver's SQL cast.
fn malformed_uuid(reference: &str) -> bool {
    !reference.contains('#')
        && reference.split('-').count() == 5
        && Uuid::parse_str(reference).is_err()
}

/// `<project>#N` whose project part Python's `uuid.UUID` takes: the qualifier as written, its
/// UUID and the sequence. The rules follow `gobby_sessions::refs` (`qualified`, `python_uuid`).
fn uuid_qualified(reference: &str) -> Option<(&str, Uuid, &str)> {
    let (project, sequence) = reference.rsplit_once('#')?;
    let first = project.chars().next()?;
    if first == '#'
        || first.is_whitespace()
        || project.contains('\n')
        || sequence.is_empty()
        || !sequence.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let text = project.replace("urn:", "").replace("uuid:", "");
    let hex: String = text
        .trim_matches(|c| c == '{' || c == '}')
        .chars()
        .filter(|&c| c != '-')
        .collect();
    if hex.len() != 32 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some((project, Uuid::try_parse(&hex).ok()?, sequence))
}

/// The session `reference` names inside a step check, confined to `project`.
///
/// The owner resolver casts a UUID qualifier as written, and a spelling Python's `uuid.UUID`
/// takes but PostgreSQL refuses would abort the check's transaction. A UUID-qualified reference
/// is therefore resolved here, once: the owner's two project lookups with bound values (the
/// UUID, then the exact name as written), then the owner's sequence lookup in the project found.
/// Every other reference goes to the owner resolver.
async fn step_session(
    txn: &Transaction<'_>,
    reference: &str,
    project: Uuid,
) -> Result<Option<SessionRecord>, TransactionError> {
    let Some((qualifier, id, sequence)) = uuid_qualified(reference) else {
        return scoped_session(txn, reference, Some(project)).await;
    };
    let mut row = txn
        .query_opt(
            "SELECT id FROM projects WHERE id = $1 AND deleted_at IS NULL",
            &[&id],
        )
        .await?;
    if row.is_none() {
        row = txn
            .query_opt(
                "SELECT id FROM projects WHERE name = $1 AND deleted_at IS NULL LIMIT 1",
                &[&qualifier],
            )
            .await?;
    }
    let Some(row) = row else {
        return Ok(None);
    };
    let qualified: Uuid = row.try_get(0)?;
    // A session of another project is outside this check's scope.
    if qualified != project {
        return Ok(None);
    }
    // A number past every stored sequence matches nothing, as in the owner resolver.
    let Ok(sequence) = sequence.parse::<i64>() else {
        return Ok(None);
    };
    let row = txn
        .query_opt(
            "SELECT id FROM sessions WHERE project_id = $1 AND seq_num = $2::bigint LIMIT 1",
            &[&project, &sequence],
        )
        .await?;
    match row {
        Some(row) => session_record(txn, row.try_get(0)?, Some(project)).await,
        None => Ok(None),
    }
}

/// The reads behind the session and task helpers of a step handler's `when`. Each runs in the
/// step check's own transaction, confined to its verified project, and takes no other connection.
/// The checkout and session folder reads answer on `host` and stay unavailable without one.
pub fn step_helper_reads(host: Option<HookRuleHost>) -> (SessionHelperReads, TaskHelperReads) {
    let sessions = session_reads(move |txn, project| step_sessions(txn, project, host.clone()));
    (sessions, Arc::new(step_tasks))
}

/// Gives a capturing closure the higher-ranked signature that inference does not find by itself.
fn session_reads<F>(build: F) -> SessionHelperReads
where
    F: for<'t> Fn(&'t Transaction<'_>, Uuid) -> Box<dyn HelperQueries + Send + 't>
        + Send
        + Sync
        + 'static,
{
    Arc::new(build)
}

fn step_sessions<'t>(
    txn: &'t Transaction<'_>,
    project: Uuid,
    host: Option<HookRuleHost>,
) -> Box<dyn HelperQueries + Send + 't> {
    Box::new(StepSessionQueries { txn, project, host })
}

fn step_tasks<'t>(txn: &'t Transaction<'_>, project: Uuid) -> Box<dyn TaskQueries + Send + 't> {
    Box::new(StepTaskQueries { txn, project })
}

/// Session reads in a step check's transaction, confined to `project`.
struct StepSessionQueries<'t, 'c> {
    txn: &'t Transaction<'c>,
    project: Uuid,
    host: Option<HookRuleHost>,
}

impl SessionQueries for StepSessionQueries<'_, '_> {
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
            if requested.is_some_and(|requested| requested != self.project) {
                return Ok(None);
            }
            step_session(self.txn, reference, self.project)
                .await
                .map_err(|_| HelperError::Seam)
        })
    }

    fn has_pending_messages<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, bool> {
        Box::pin(reads::has_pending_messages(self.txn, session_id))
    }

    fn has_pending_stop_signal<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, bool> {
        Box::pin(async move {
            let session_id = Uuid::parse_str(session_id).map_err(|_| HelperError::Seam)?;
            let signal = stop::get_signal_scoped_in(self.txn, session_id, self.project)
                .await
                .map_err(|_| HelperError::Seam)?;
            Ok(signal.is_some_and(|signal| signal.acknowledged_at.is_none()))
        })
    }

    fn pending_message_count<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, u64> {
        Box::pin(reads::pending_message_count(self.txn, session_id))
    }

    fn role<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, SessionRole> {
        Box::pin(async move {
            let session_id = Uuid::parse_str(session_id).map_err(|_| HelperError::Seam)?;
            effective_agent_role_in(self.txn, session_id, Some(self.project))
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

    fn agent_run<'a>(&'a mut self, run_id: &'a str) -> QueryFuture<'a, Option<AgentRunRecord>> {
        Box::pin(reads::agent_run(self.txn, run_id))
    }

    fn message<'a>(&'a mut self, message_id: &'a str) -> QueryFuture<'a, Option<MessageRecord>> {
        Box::pin(reads::message(self.txn, message_id))
    }

    fn project_context<'a>(
        &'a mut self,
        path: &'a str,
    ) -> QueryFuture<'a, Option<Map<String, Value>>> {
        Box::pin(reads::project_context(path))
    }

    fn assigned_run_checkout<'a>(
        &'a mut self,
        session_id: &'a str,
    ) -> QueryFuture<'a, Option<String>> {
        let Some(host) = &self.host else {
            return unavailable();
        };
        Box::pin(reads::assigned_run_checkout(self.txn, session_id, host))
    }

    fn predecessor_folder_readable<'a>(
        &'a mut self,
        caller: &'a str,
        folder: &'a str,
    ) -> QueryFuture<'a, bool> {
        let Some(host) = &self.host else {
            return unavailable();
        };
        Box::pin(reads::predecessor_folder_readable(
            self.txn, caller, folder, host,
        ))
    }
}

/// The stored definition reads of `hook_definition_reads`, confined to the verified project: a
/// session elsewhere has no definition, and another project's rows are never read.
impl AgentDefinitions for StepSessionQueries<'_, '_> {
    fn session_definition<'a>(
        &'a mut self,
        session_id: &'a str,
    ) -> QueryFuture<'a, Option<DefinitionRecord>> {
        Box::pin(async move {
            let Ok(session) = session_id.parse::<Uuid>() else {
                return Ok(None);
            };
            let role = effective_agent_role_in(self.txn, session, Some(self.project))
                .await
                .map_err(|_| HelperError::Seam)?;
            let Some(Some(Value::String(name))) = role else {
                return Ok(None);
            };
            if name.is_empty() {
                return Ok(None);
            }
            let row = read_named_agent_definition_in(self.txn, &name, Some(self.project))
                .await
                .map_err(|_| HelperError::Seam)?;
            Ok(row
                .filter(|row| row.enabled)
                .and_then(|row| record(row, NameSource::Row).ok()))
        })
    }

    fn named_definition<'a>(
        &'a mut self,
        name: &'a str,
        project_id: Option<&'a str>,
    ) -> QueryFuture<'a, Option<Result<DefinitionRecord, InvalidDefinition>>> {
        Box::pin(async move {
            let requested = project_id
                .map(Uuid::parse_str)
                .transpose()
                .map_err(|_| HelperError::Exception)?;
            if requested.is_some_and(|requested| requested != self.project) {
                return Ok(None);
            }
            let row = read_named_agent_definition_in(self.txn, name, requested)
                .await
                .map_err(|_| HelperError::Seam)?;
            Ok(row.map(|row| record(row, NameSource::Body)))
        })
    }
}

/// Task reads in a step check's transaction, confined to `project`.
struct StepTaskQueries<'t, 'c> {
    txn: &'t Transaction<'c>,
    project: Uuid,
}

impl TaskQueries for StepTaskQueries<'_, '_> {
    fn task_id<'a>(&'a mut self, reference: &'a str) -> QueryFuture<'a, Option<String>> {
        Box::pin(async move {
            // A UUID reference reaches the resolver's SQL cast only in canonical form: a form the
            // parser accepts and PostgreSQL rejects would abort the check's transaction.
            let canonical;
            let reference = if !reference.contains('#') && reference.split('-').count() == 5 {
                let Ok(id) = Uuid::parse_str(reference) else {
                    return Ok(None);
                };
                canonical = id.to_string();
                canonical.as_str()
            } else {
                reference
            };
            let resolved = resolve_task_reference_with(
                self.txn,
                |txn, statement, params| Box::pin(txn.query(statement, params)),
                reference,
                &self.project.to_string(),
            )
            .await
            .map_err(|_: TransactionError| HelperError::Seam)?;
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
            let task = read_rule_task_in(self.txn, reference, Some(self.project))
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
}

fn unavailable<'a, T>() -> QueryFuture<'a, T> {
    Box::pin(async { Err(HelperError::UnavailableReader) })
}
