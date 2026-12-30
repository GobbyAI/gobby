//! The Tasks family's MCP surface: its three public servers, the ordered fragments it
//! contributes to them, and the compact task page.
//!
//! A server's tools list in Python's merger order. Each fragment names the slot it fills,
//! and [`compose`] orders fragments by slot, keeping contribution order inside a slot, so
//! later chunks join a server by adding a fragment at their own slot. `ToolRegistry::new`
//! then refuses a duplicate tool and a conflicting server description.
//!
//! Every handler returns the tool's bare result, as Python's internal registry hands it to both
//! of its transports. The gateway shapes it for `/mcp`.

mod claim_transfer;
mod closure;
mod commit_links;
mod create;
mod delegate;
mod delete;
mod descriptors;
mod evidence;
mod isoformat;
mod labels;
mod land_commit;
mod landing;
mod listing;
mod observed_files;
mod ops;
mod ops_expansion;
mod ops_expansion_output;
mod ops_expansion_qa;
mod ops_expansion_runs;
mod ops_plan;
mod ops_reindex;
mod ops_write;
mod scope;
mod tools;
mod update;
mod write;

pub(crate) use write::notify_parent;

use std::borrow::Cow;
use std::future::Future;
use std::marker::PhantomData;
use std::sync::Arc;

use gobby_core::daemon_git::DaemonGit;
use gobby_core::family::{ConfigEpoch, FramePublisher};
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_core::postgres_pool::{Pool, PoolError, TransactionError};
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};
use tokio::sync::watch;
use uuid::Uuid;

use crate::closure::ClosureEvaluator;
use crate::write::WriteError;
use crate::write::claim_transfer::CheckoutProbe;
use crate::write::claims::SessionActivity;

pub use crate::landing::LandCandidateServices;
pub use closure::CloseCandidateServices;
pub use listing::compact_page;
pub(crate) use listing::{TASK_TYPE_ALIASES, TASK_TYPES, sort, task_type_filter_values};
pub use ops_expansion_runs::{
    ExpansionRuns, Resumed, RunRefusal, StartRun, Started, expansion_run_fragment,
};

/// `gobby-tasks` (`src/gobby/mcp_proxy/tools/tasks/_factory.py:63-66`).
pub const TASKS_SERVER: &str = "gobby-tasks";
pub const TASKS_DESCRIPTION: &str = "Task management - CRUD, dependencies and backup";

/// `gobby-tasks-ops` (`src/gobby/mcp_proxy/tools/tasks/_ops_factory.py:69-72`).
pub const OPS_SERVER: &str = "gobby-tasks-ops";
pub const OPS_DESCRIPTION: &str = "Task operations - expansion, affected files, reindex";

/// `gobby-hub` (`src/gobby/mcp_proxy/tools/hub.py:43-46`).
pub const HUB_SERVER: &str = "gobby-hub";
pub const HUB_DESCRIPTION: &str = "Hub (cross-project) queries and system info - get_machine_id, list_all_projects (for cross-project task creation), list_cross_project_tasks, list_cross_project_sessions, hub_stats";

/// The place a fragment's tools take in its server's listing: Python's `merge_from` order
/// for `gobby-tasks` and `gobby-tasks-ops`, and declaration order for `gobby-hub`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Slot {
    TasksCrud,
    TasksLifecycle,
    TasksSession,
    TasksSearch,
    TasksDependency,
    TasksReadiness,
    TasksAffectedFiles,
    TasksBackup,
    TasksCommits,
    TasksAttestations,
    OpsExpansion,
    OpsAffectedFilesWrite,
    OpsAffectedFiles,
    OpsArtifactsWrite,
    OpsArtifacts,
    OpsReindex,
    OpsDoctor,
    OpsStats,
    OpsValidationHistory,
    OpsRestore,
    OpsLanding,
    HubIdentity,
    HubProjects,
    HubCrossProjectTasks,
    HubCrossProjectSessions,
    HubStats,
}

/// One contribution to a server at one slot.
pub struct Fragment {
    pub slot: Slot,
    pub family: Box<dyn ToolFamily>,
}

/// The fragments in listing order: by slot, contribution order inside a slot.
pub fn compose(mut fragments: Vec<Fragment>) -> Vec<Box<dyn ToolFamily>> {
    // A stable sort keeps contribution order inside a slot.
    fragments.sort_by_key(|fragment| fragment.slot);
    fragments
        .into_iter()
        .map(|fragment| fragment.family)
        .collect()
}

/// B0-READ's read fragments over the shared pool.
pub fn read_fragments(pool: Arc<Pool>) -> Vec<Fragment> {
    let fragment = |slot, server, description, build| Fragment {
        slot,
        family: Box::new(Reads {
            server,
            description,
            pool: Arc::clone(&pool),
            build,
        }),
    };
    vec![
        fragment(
            Slot::TasksCrud,
            TASKS_SERVER,
            TASKS_DESCRIPTION,
            tools::crud,
        ),
        fragment(
            Slot::TasksSession,
            TASKS_SERVER,
            TASKS_DESCRIPTION,
            tools::session,
        ),
        fragment(
            Slot::TasksSearch,
            TASKS_SERVER,
            TASKS_DESCRIPTION,
            tools::search,
        ),
        fragment(
            Slot::TasksDependency,
            TASKS_SERVER,
            TASKS_DESCRIPTION,
            tools::dependency,
        ),
        fragment(
            Slot::TasksReadiness,
            TASKS_SERVER,
            TASKS_DESCRIPTION,
            tools::readiness,
        ),
        fragment(
            Slot::TasksCommits,
            TASKS_SERVER,
            TASKS_DESCRIPTION,
            tools::commits,
        ),
        fragment(
            Slot::OpsAffectedFiles,
            OPS_SERVER,
            OPS_DESCRIPTION,
            ops::affected_files,
        ),
        fragment(
            Slot::OpsArtifacts,
            OPS_SERVER,
            OPS_DESCRIPTION,
            ops::artifacts,
        ),
        fragment(
            Slot::HubCrossProjectTasks,
            HUB_SERVER,
            HUB_DESCRIPTION,
            ops::hub,
        ),
    ]
}

/// B0-WRITE's write fragments over the shared pool.
pub fn write_fragments(pool: Arc<Pool>) -> Vec<Fragment> {
    let fragment = |slot, build| Fragment {
        slot,
        family: Box::new(Reads {
            server: TASKS_SERVER,
            description: TASKS_DESCRIPTION,
            pool: Arc::clone(&pool),
            build,
        }),
    };
    vec![
        fragment(Slot::TasksCrud, write::crud),
        fragment(Slot::TasksLifecycle, write::lifecycle),
        fragment(Slot::TasksDependency, write::dependency),
    ]
}

/// The dormant backup candidate, separate from the production registry until activation.
pub fn backup_candidate_fragment(pool: Arc<Pool>) -> Fragment {
    Fragment {
        slot: Slot::TasksBackup,
        family: Box::new(Reads {
            server: TASKS_SERVER,
            description: TASKS_DESCRIPTION,
            pool,
            build: write::backup,
        }),
    }
}

/// The dormant claim candidate, separate from the production registry until activation.
/// `publisher` carries the `task_progress` frames an escalation or de-escalation sends.
/// `probe` inspects a claim holder's checkout before a release or hand-off; without one, both
/// refuse as an unresolved checkout. It also reads the edits a session made before `claim_task`;
/// without one, a session that has any is refused. `activity` marks the calling session active
/// before `claim_task` claims; without one, no session can be, and the claim is refused.
///
/// The fragments follow Python's listing: `reopen_task` first in the lifecycle slot, so a caller
/// contributes it before the lifecycle's `delete_task`, then the claim tools, and
/// `link_task_to_session` at the head of the session slot.
pub fn claim_candidate_fragments(
    pool: Arc<Pool>,
    current_machine: Uuid,
    publisher: Option<Arc<dyn FramePublisher>>,
    probe: Option<Arc<dyn CheckoutProbe>>,
    activity: Option<Arc<dyn SessionActivity>>,
) -> Vec<Fragment> {
    let part = |slot, part| Fragment {
        slot,
        family: Box::new(ClaimCandidate {
            pool: Arc::clone(&pool),
            current_machine,
            publisher: publisher.clone(),
            probe: probe.clone(),
            activity: activity.clone(),
            part,
        }),
    };
    vec![
        part(Slot::TasksLifecycle, ClaimPart::Reopen),
        part(Slot::TasksLifecycle, ClaimPart::Claims),
        part(Slot::TasksSession, ClaimPart::Link),
    ]
}

/// The claim candidate's tools one fragment serves.
#[derive(Clone, Copy)]
enum ClaimPart {
    Reopen,
    Claims,
    Link,
}

struct ClaimCandidate {
    pool: Arc<Pool>,
    current_machine: Uuid,
    publisher: Option<Arc<dyn FramePublisher>>,
    probe: Option<Arc<dyn CheckoutProbe>>,
    activity: Option<Arc<dyn SessionActivity>>,
    part: ClaimPart,
}

impl ToolFamily for ClaimCandidate {
    fn server(&self) -> ToolServer {
        let tools = match self.part {
            ClaimPart::Reopen => write::reopen_candidate(&self.pool, self.current_machine),
            ClaimPart::Claims => write::claim_candidate(
                &self.pool,
                self.current_machine,
                self.publisher.clone(),
                self.probe.clone(),
                self.activity.clone(),
            ),
            ClaimPart::Link => write::link_candidate(&self.pool, self.current_machine),
        };
        ToolServer::new(TASKS_SERVER, TASKS_DESCRIPTION, tools)
    }
}

/// The dormant delete candidate, separate from the production registry until activation,
/// where its `delete_task` replaces the waiting one of [`write_fragments`]. `evaluator`
/// closes the parent a delete vacates.
pub fn delete_candidate_fragment(
    pool: Arc<Pool>,
    current_machine: Uuid,
    evaluator: Arc<dyn ClosureEvaluator>,
) -> Fragment {
    Fragment {
        slot: Slot::TasksLifecycle,
        family: Box::new(DeleteCandidate {
            pool,
            current_machine,
            evaluator,
        }),
    }
}

struct DeleteCandidate {
    pool: Arc<Pool>,
    current_machine: Uuid,
    evaluator: Arc<dyn ClosureEvaluator>,
}

impl ToolFamily for DeleteCandidate {
    fn server(&self) -> ToolServer {
        ToolServer::new(
            TASKS_SERVER,
            TASKS_DESCRIPTION,
            delete::tools(
                &self.pool,
                self.current_machine,
                Arc::clone(&self.evaluator),
            ),
        )
    }
}

/// The dormant update candidate (`update_task`, `add_label` and `remove_label`), separate from
/// the production registry until activation, which lists none of them yet. `evaluator` closes the parent an update moves a task out of.
pub fn update_candidate_fragment(
    pool: Arc<Pool>,
    current_machine: Uuid,
    evaluator: Arc<dyn ClosureEvaluator>,
) -> Fragment {
    Fragment {
        slot: Slot::TasksCrud,
        family: Box::new(UpdateCandidate {
            pool,
            current_machine,
            evaluator,
        }),
    }
}

struct UpdateCandidate {
    pool: Arc<Pool>,
    current_machine: Uuid,
    evaluator: Arc<dyn ClosureEvaluator>,
}

impl ToolFamily for UpdateCandidate {
    fn server(&self) -> ToolServer {
        let mut tools = update::tools(
            &self.pool,
            self.current_machine,
            Arc::clone(&self.evaluator),
        );
        tools.extend(labels::tools(&self.pool, self.current_machine));
        ToolServer::new(TASKS_SERVER, TASKS_DESCRIPTION, tools)
    }
}

/// The dormant create candidate, separate from the production registry until activation, where
/// its `create_task` replaces the waiting one of [`write_fragments`]. `config` is the process's
/// configuration epoch: each call reads the live `gobby-tasks.show_result_on_create` from the
/// current epoch, as Python reads each operation's (`_context.py:99-107`), and when it is true
/// the whole task answers instead of its ids. `activity` marks the calling session active before
/// `claim=true` claims; without one, no session can be, and the task is created unclaimed.
/// `probe` reads the edits the session made before such a claim.
pub fn create_candidate_fragment(
    pool: Arc<Pool>,
    current_machine: Uuid,
    config: watch::Receiver<ConfigEpoch>,
    activity: Option<Arc<dyn SessionActivity>>,
    probe: Option<Arc<dyn CheckoutProbe>>,
) -> Fragment {
    Fragment {
        slot: Slot::TasksCrud,
        family: Box::new(CreateCandidate {
            pool,
            current_machine,
            config,
            activity,
            probe,
        }),
    }
}

struct CreateCandidate {
    pool: Arc<Pool>,
    current_machine: Uuid,
    config: watch::Receiver<ConfigEpoch>,
    activity: Option<Arc<dyn SessionActivity>>,
    probe: Option<Arc<dyn CheckoutProbe>>,
}

impl ToolFamily for CreateCandidate {
    fn server(&self) -> ToolServer {
        ToolServer::new(
            TASKS_SERVER,
            TASKS_DESCRIPTION,
            create::tools(
                &self.pool,
                self.current_machine,
                self.config.clone(),
                self.activity.clone(),
                self.probe.clone(),
            ),
        )
    }
}

/// The operator extensions on `gobby-tasks-ops`. They have no Python MCP equivalent, so no
/// production listing composes them; each admits only the operator.
pub fn operator_fragments(pool: Arc<Pool>) -> Vec<Fragment> {
    let fragment = |slot, build| Fragment {
        slot,
        family: Box::new(Reads {
            server: OPS_SERVER,
            description: OPS_DESCRIPTION,
            pool: Arc::clone(&pool),
            build,
        }),
    };
    vec![
        fragment(Slot::OpsDoctor, write::doctor),
        fragment(Slot::OpsStats, write::stats),
        fragment(Slot::OpsValidationHistory, write::validation_history),
        fragment(Slot::OpsRestore, write::restore),
    ]
}

/// The observed-files candidate, separate from the production registry until activation.
pub fn observed_files_candidate_fragments(
    pool: Arc<Pool>,
    git: Arc<DaemonGit>,
    current_machine: String,
) -> Vec<Fragment> {
    vec![observed_files::fragment(pool, git, current_machine)]
}

/// The dormant commit-link candidate, separate from the production registry until activation.
/// It shares its slot with `get_task_diff`, so compose it before [`read_fragments`] to list the
/// commit tools in Python's order.
pub fn commit_link_candidate_fragments(pool: Arc<Pool>, current_machine: String) -> Vec<Fragment> {
    commit_links::fragments(pool, current_machine)
}

/// The dormant annotation-write candidate on `gobby-tasks-ops`, separate from the production
/// registry until activation.
pub fn annotation_candidate_fragments(pool: Arc<Pool>, current_machine: Uuid) -> Vec<Fragment> {
    ops_write::fragments(pool, current_machine)
}

/// The dormant `reindex_tasks` candidate on `gobby-tasks-ops`, separate from the production
/// registry until activation.
pub fn reindex_candidate_fragments(pool: Arc<Pool>) -> Vec<Fragment> {
    vec![Fragment {
        slot: Slot::OpsReindex,
        family: Box::new(Reads {
            server: OPS_SERVER,
            description: OPS_DESCRIPTION,
            pool,
            build: ops_reindex::tools,
        }),
    }]
}

/// Opens a synchronous hub connection for the code-index reads of plan validation, which run on
/// a blocking thread. The daemon supplies it at activation, so no database address reaches this
/// crate.
pub type HubConnector = Arc<dyn Fn() -> Result<postgres::Client, postgres::Error> + Send + Sync>;

/// The dormant `validate_plan_file` candidate on `gobby-tasks-ops`, separate from the production
/// registry until activation. `current_machine` is this daemon's machine: the checkout and the
/// code index are read for it.
pub fn plan_file_candidate_fragments(
    pool: Arc<Pool>,
    current_machine: Uuid,
    connect: HubConnector,
    config: watch::Receiver<ConfigEpoch>,
) -> Vec<Fragment> {
    vec![ops_plan::fragment(pool, current_machine, connect, config)]
}

/// Dormant expansion-run tools for explicit candidate composition. Contribute them
/// before the plan-file candidate to preserve their order in the shared expansion slot.
/// `evaluator` closes the parents a reset leaves without children.
pub fn expansion_candidate_fragments(
    pool: Arc<Pool>,
    evaluator: Arc<dyn ClosureEvaluator>,
    config: tokio::sync::watch::Receiver<gobby_core::family::ConfigEpoch>,
) -> Vec<Fragment> {
    let reads = |slot, build| Fragment {
        slot,
        family: Box::new(Reads {
            server: OPS_SERVER,
            description: OPS_DESCRIPTION,
            pool: Arc::clone(&pool),
            build,
        }),
    };
    vec![
        Fragment {
            slot: Slot::OpsExpansion,
            family: Box::new(ops_expansion_output::ResetFamily {
                pool: Arc::clone(&pool),
                evaluator,
            }),
        },
        reads(Slot::OpsExpansion, ops_expansion::tools),
        Fragment {
            slot: Slot::OpsExpansion,
            family: Box::new(ops_expansion_qa::QaFamily {
                pool: Arc::clone(&pool),
                config,
            }),
        },
        reads(Slot::OpsAffectedFiles, ops_expansion_output::wire_tool),
    ]
}

/// The dormant `set_landing_freeze` candidate on `gobby-tasks-ops`, separate from the production
/// registry until activation.
pub fn landing_freeze_candidate_fragments(
    pool: Arc<Pool>,
    git: Arc<DaemonGit>,
    current_machine: String,
) -> Vec<Fragment> {
    vec![landing::fragment(pool, git, current_machine)]
}

/// The dormant `land_commit` candidate on `gobby-tasks-ops`. Contributed after
/// [`landing_freeze_candidate_fragments`], it lists in Python's order.
pub fn land_commit_candidate_fragments(
    pool: Arc<Pool>,
    services: LandCandidateServices,
) -> Vec<Fragment> {
    vec![land_commit::fragment(pool, services)]
}

/// Dormant close and evidence writes for explicit candidate composition.
pub fn close_candidate_fragments(
    pool: Arc<Pool>,
    services: CloseCandidateServices,
) -> Vec<Fragment> {
    close_candidate_fragments_with_probe(pool, services, None)
}

/// Bind a local checkout probe for the opt-in attestation rule. This keeps the
/// ordinary close candidate usable without authorizing a checkout-less transfer.
pub fn close_candidate_fragments_with_probe(
    pool: Arc<Pool>,
    services: CloseCandidateServices,
    probe: Option<Arc<dyn CheckoutProbe>>,
) -> Vec<Fragment> {
    let services = Arc::new(services);
    vec![
        Fragment {
            slot: Slot::TasksLifecycle,
            family: Box::new(closure::Lifecycle {
                pool: Arc::clone(&pool),
                services: Arc::clone(&services),
            }),
        },
        Fragment {
            slot: Slot::TasksAttestations,
            family: Box::new(closure::Attestations {
                pool,
                policy: Arc::clone(&services.admission),
                checkout: probe.map(|probe| (services.machine, probe)),
            }),
        },
    ]
}

/// Dormant task evidence reads for explicit composition.
pub fn attestation_fragment(pool: Arc<Pool>) -> Fragment {
    Fragment {
        slot: Slot::TasksAttestations,
        family: Box::new(Reads {
            server: TASKS_SERVER,
            description: TASKS_DESCRIPTION,
            pool,
            build: tools::attestations,
        }),
    }
}

/// One server contribution whose tools run over `pool`.
struct Reads {
    server: &'static str,
    description: &'static str,
    pool: Arc<Pool>,
    build: fn(&Arc<Pool>) -> Vec<ToolDefinition>,
}

impl ToolFamily for Reads {
    fn server(&self) -> ToolServer {
        ToolServer::new(self.server, self.description, (self.build)(&self.pool))
    }
}

/// One task's compact row as built before bounding, with the task's id for the full-fetch
/// pointer (`tasks/_listing.py:83-112`).
pub struct CompactRow {
    pub task_id: String,
    pub row: Vec<Value>,
}

/// `normalize_internal_success_result` (`tools/internal.py:80-91`): a successful result without
/// its top-level `success: true`.
fn bare(mut result: Value) -> Value {
    if let Value::Object(map) = &mut result
        && map.get("success") == Some(&Value::Bool(true))
    {
        map.retain(|key, _| key != "success");
    }
    result
}

/// A raised Python exception: the gateway renders it as a failed call.
pub(crate) fn raised(error: impl std::fmt::Display) -> ToolError {
    ToolError::Failed {
        code: "EXECUTION_ERROR".into(),
        message: error.to_string(),
    }
}

fn pool_failure(_error: PoolError) -> ToolError {
    raised("Task storage is temporarily unavailable.")
}

pub(crate) fn write_failure(error: WriteError) -> ToolError {
    match error {
        WriteError::Transaction(TransactionError::Pool(error)) => pool_failure(error),
        other => raised(other),
    }
}

/// A tool's Python input schema, as recorded from Python's discovery answer.
pub(crate) trait Recorded: Send + 'static {
    const NAME: &'static str;
    const SCHEMA: &'static str;
}

/// Declares a marker type per tool whose input schema is Python's recorded one.
macro_rules! recorded {
    ($marker:ident, $schema:expr) => {
        pub(crate) struct $marker;
        impl $crate::mcp::Recorded for $marker {
            const NAME: &'static str = stringify!($marker);
            const SCHEMA: &'static str = $schema;
        }
    };
}
pub(crate) use recorded;

/// A tool's arguments, as the registry validated them against Python's recorded input
/// schema. Python calls the tool with the arguments as keywords, so an absent or null key
/// takes the parameter's default.
pub(crate) struct Arguments<R>(Map<String, Value>, PhantomData<R>);

impl<'de, R> Deserialize<'de> for Arguments<R> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Map::deserialize(deserializer).map(|map| Self(map, PhantomData))
    }
}

impl<R: Recorded> JsonSchema for Arguments<R> {
    fn schema_name() -> Cow<'static, str> {
        Cow::Borrowed(R::NAME)
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        serde_json::from_str(R::SCHEMA).expect("a recorded input schema")
    }
}

impl<R> Arguments<R> {
    pub(crate) fn value(&self, key: &str) -> Option<&Value> {
        self.0.get(key).filter(|value| !value.is_null())
    }

    pub(crate) fn str(&self, key: &str) -> Option<&str> {
        self.value(key).and_then(Value::as_str)
    }

    pub(crate) fn bool(&self, key: &str) -> Option<bool> {
        self.value(key).and_then(Value::as_bool)
    }

    pub(crate) fn int(&self, key: &str) -> Option<i64> {
        self.value(key).and_then(Value::as_i64)
    }

    pub(crate) fn strings(&self, key: &str) -> Option<Vec<&str>> {
        self.value(key)
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).collect())
    }
}

/// A read-only tool with Python's `description`, `brief` and recorded schema `R`, whose
/// handler gets the pool, the caller context and the arguments.
pub(crate) fn read_tool<R, F, Fut>(
    pool: &Arc<Pool>,
    name: &'static str,
    description: &'static str,
    brief: &'static str,
    handler: F,
) -> ToolDefinition
where
    R: Recorded,
    F: Fn(Arc<Pool>, ToolContext, Arguments<R>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Value, ToolError>> + Send + 'static,
{
    tool(pool, name, description, brief, handler).read_only(true)
}

/// A tool built as [`read_tool`] builds one, without the read-only mark.
pub(crate) fn tool<R, F, Fut>(
    pool: &Arc<Pool>,
    name: &'static str,
    description: &'static str,
    brief: &'static str,
    handler: F,
) -> ToolDefinition
where
    R: Recorded,
    F: Fn(Arc<Pool>, ToolContext, Arguments<R>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Value, ToolError>> + Send + 'static,
{
    let pool = Arc::clone(pool);
    ToolDefinition::new::<Arguments<R>, _, _>(name, description, move |context, arguments| {
        let call = handler(Arc::clone(&pool), context, arguments);
        async move { call.await.map(bare) }
    })
    .brief(brief)
}

#[cfg(test)]
mod error_tests {
    use deadpool_postgres::HookError;
    use gobby_core::postgres_pool::TransactionError;

    use super::{PoolError, ToolError, WriteError, pool_failure, write_failure};

    const STORAGE_UNAVAILABLE: &str = "Task storage is temporarily unavailable.";

    fn assert_execution_error(error: ToolError, expected_message: &str) {
        let ToolError::Failed { code, message } = error else {
            panic!("expected a structured execution failure");
        };
        assert_eq!(code, "EXECUTION_ERROR");
        assert_eq!(message, expected_message);
    }

    fn synthetic_pool_error() -> PoolError {
        PoolError::RuntimeRoleUnavailable {
            endpoint: "test-hub.invalid".into(),
            source: HookError::message("synthetic role refusal"),
        }
    }

    #[test]
    fn direct_pool_failure_has_fixed_public_message() {
        assert_execution_error(pool_failure(synthetic_pool_error()), STORAGE_UNAVAILABLE);
    }

    #[test]
    fn wrapped_pool_failure_has_fixed_public_message() {
        let error = WriteError::Transaction(TransactionError::Pool(synthetic_pool_error()));
        assert_execution_error(write_failure(error), STORAGE_UNAVAILABLE);
    }

    #[test]
    fn write_domain_failure_preserves_its_message() {
        let error = WriteError::SelfDependency;
        assert_execution_error(write_failure(error), "Task cannot depend on itself");
    }
}
