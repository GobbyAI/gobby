//! The dormant `gobby-tasks-ops` `validate_plan_file`
//! (`mcp_proxy/tools/tasks/_expansion_registry.py:820-862`).
//!
//! Python resolves the caller's project, then its primary checkout on the session's machine (or
//! this daemon's, with no session) through `require_root` (`tasks/_context.py:127-162`), with no
//! worktree overlay. The plan file and the code index are both read against that one root, and
//! symbol validation is required.
//!
//! Differences from Python: a plan path outside the checkout, or through a symlink, is refused
//! with a fixed text (F6, F7, from `gobby_plans::plan_file`), and with no verified primary root
//! the call is refused before any file read with Python's checkout error shapes (F9,
//! python-differences row 146), where Python reads the path as given.
//!
//! Outside Unix the tool is listed with the same descriptor and place, but every call is refused
//! with a fixed `platform_unsupported` answer before any pool, checkout or index access: the
//! checkout reader (`gobby_plans::plan_file`, over `gobby_core::checkout_paths`) and the landing
//! proof (`gobby_plans::completed_sections`, over `gobby_core::git_checkout`) exist only on Unix.
//! Python's handler has no platform gate and reads the plan on every platform
//! (`_expansion_registry.py:820-848`).

use std::sync::Arc;

use gobby_core::config::plan_file_limit;
use gobby_core::family::ConfigEpoch;
use gobby_core::mcp::{ToolDefinition, ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;
use tokio::sync::watch;
use uuid::Uuid;

use super::{Fragment, HubConnector, OPS_DESCRIPTION, OPS_SERVER, Slot, recorded, tool};

recorded!(ValidatePlanFile, VALIDATE_PLAN_FILE_SCHEMA);

const VALIDATE_PLAN_FILE_DESCRIPTION: &str = "Validate a Plan-Coverage Contract plan file.";
const VALIDATE_PLAN_FILE_BRIEF: &str =
    "Validate a Plan-Coverage Contract plan file. Requires: plan_file";
const VALIDATE_PLAN_FILE_SCHEMA: &str = r#"{"type":"object","properties":{"plan_file":{"type":"string","description":"Plan file path"}},"required":["plan_file"]}"#;

/// The tool at its listing place, after the expansion tools Python registers before it.
pub(super) fn fragment(
    pool: Arc<Pool>,
    current_machine: Uuid,
    connect: HubConnector,
    config: watch::Receiver<ConfigEpoch>,
) -> Fragment {
    Fragment {
        slot: Slot::OpsExpansion,
        family: Box::new(PlanFile {
            pool,
            current_machine,
            connect,
            config,
        }),
    }
}

struct PlanFile {
    pool: Arc<Pool>,
    current_machine: Uuid,
    connect: HubConnector,
    config: watch::Receiver<ConfigEpoch>,
}

impl ToolFamily for PlanFile {
    fn server(&self) -> ToolServer {
        ToolServer::new(OPS_SERVER, OPS_DESCRIPTION, vec![self.tool()])
    }
}

impl PlanFile {
    fn tool(&self) -> ToolDefinition {
        let machine = self.current_machine;
        let connect = Arc::clone(&self.connect);
        let config = self.config.clone();
        tool::<ValidatePlanFile, _, _>(
            &self.pool,
            "validate_plan_file",
            VALIDATE_PLAN_FILE_DESCRIPTION,
            VALIDATE_PLAN_FILE_BRIEF,
            move |pool, context, arguments| {
                let max_bytes = plan_file_limit::effective(
                    config.borrow().active_values.get(plan_file_limit::KEY),
                );
                validate_plan_file(
                    pool,
                    machine,
                    Arc::clone(&connect),
                    context,
                    arguments,
                    max_bytes,
                )
            },
        )
    }
}

/// Outside Unix: the fixed, path-free refusal, before any pool, checkout or index access.
#[cfg(not(unix))]
async fn validate_plan_file(
    _pool: Arc<Pool>,
    _current_machine: Uuid,
    _connect: HubConnector,
    _context: gobby_core::mcp::ToolContext,
    _arguments: super::Arguments<ValidatePlanFile>,
    _max_bytes: u64,
) -> Result<serde_json::Value, gobby_core::mcp::ToolError> {
    Ok(serde_json::json!({
        "success": false,
        "error": "plan file validation requires a Unix checkout reader; the plan was not read",
        "error_type": "platform_unsupported",
    }))
}

#[cfg(unix)]
use checkout_read::validate_plan_file;

/// The plan read and validation in the caller's primary checkout, over Unix-only readers.
#[cfg(unix)]
mod checkout_read {
    use std::path::PathBuf;
    use std::sync::Arc;

    use gobby_core::mcp::{ToolCaller, ToolContext, ToolError};
    use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
    use gobby_plans::completed_sections::LandingRoots;
    use gobby_plans::plan_answer::{PlanFileOutcome, plan_answer};
    use gobby_plans::plan_file::read_plan_file;
    use gobby_plans::plan_validation::{
        PlanCompletionOutcome, PlanValidationOptions, validate_plan_through_completion,
    };
    use gobby_plans::symbol_targets::{ContextValue, HubSymbolIndex, ProjectContext};
    use serde_json::Value;
    use tokio::runtime::Handle;
    use uuid::Uuid;

    use super::ValidatePlanFile;
    use crate::git::require_root_in;
    use crate::mcp::{Arguments, HubConnector, pool_failure, raised, scope};
    use crate::targets::CheckoutRefusal;

    /// F9's text: the call proves no project whose checkout could hold the plan.
    const NO_VERIFIED_PROJECT: &str = "no verified caller project for project checkout";

    /// The caller's verified project and, for an agent bearer, its verified session. A verified
    /// operator (an API key or an unconfined browser) names its project through the gateway
    /// context and has no session. An unverified or daemon-owned call proves no project.
    fn caller(context: &ToolContext) -> Option<(&str, Option<&str>)> {
        match context.caller.as_ref()? {
            ToolCaller::Session {
                session_id,
                project_id,
                ..
            }
            | ToolCaller::Agent {
                session_id,
                project_id,
                ..
            } => Some((project_id, Some(session_id))),
            ToolCaller::ApiKey { .. } | ToolCaller::Browser { .. } => {
                scope::context_project(context).map(|project| (project, None))
            }
            ToolCaller::DaemonOwned { .. } => None,
        }
    }

    /// `require_root` for the call (`tasks/_context.py:127-162`): the primary checkout of `project`
    /// on the session's machine, which must be this one, or on this machine with no session.
    async fn primary_root(
        tx: &Transaction<'_>,
        project: &str,
        session: Option<&str>,
        current_machine: Uuid,
    ) -> Result<Result<PathBuf, CheckoutRefusal>, TransactionError> {
        let current = current_machine.to_string();
        if let Some(session) = session {
            let owner: Option<String> = tx
                .query_opt(
                    "SELECT machine_id::text FROM sessions WHERE id = $1::text::uuid",
                    &[&session],
                )
                .await?
                .map(|row| row.try_get(0))
                .transpose()?;
            let Some(owner) = owner else {
                return Ok(Err(CheckoutRefusal::Unresolved(format!(
                    "session {session} has no machine_id for project checkout"
                ))));
            };
            if owner != current {
                return Ok(Err(CheckoutRefusal::MachineMismatch {
                    project: project.to_owned(),
                    owner,
                    current,
                }));
            }
        }
        Ok(match require_root_in(tx, project, &current).await? {
            Ok(root) => Ok(PathBuf::from(root)),
            Err(error) => Err(CheckoutRefusal::Unresolved(
                error.message(project, &current),
            )),
        })
    }

    fn transaction_failure(error: TransactionError) -> ToolError {
        match error {
            TransactionError::Pool(error) => pool_failure(error),
            other => raised(other),
        }
    }

    pub(super) async fn validate_plan_file(
        pool: Arc<Pool>,
        current_machine: Uuid,
        connect: HubConnector,
        context: ToolContext,
        arguments: Arguments<ValidatePlanFile>,
        max_bytes: u64,
    ) -> Result<Value, ToolError> {
        let Some((project, session)) = caller(&context) else {
            return Ok(CheckoutRefusal::Unresolved(NO_VERIFIED_PROJECT.to_owned()).answer());
        };
        let root = pool
            .transaction(None, async |tx| {
                primary_root(tx, project, session, current_machine).await
            })
            .await
            .map_err(transaction_failure)?;
        let root = match root {
            Ok(root) => root,
            Err(refusal) => return Ok(refusal.answer()),
        };
        let validation = Validation {
            handle: Handle::current(),
            pool,
            current_machine,
            connect,
            project_id: Uuid::parse_str(project).map_err(raised)?,
            project: project.to_owned(),
            root,
            plan_file: PathBuf::from(arguments.str("plan_file").unwrap_or_default()),
            max_bytes,
        };
        // The file, Git and code-index reads block, so the whole validation runs off the runtime;
        // the completion lookup is driven back on it.
        tokio::task::spawn_blocking(move || validation.answer())
            .await
            .map_err(raised)
    }

    /// One plan file's validation in its caller's primary checkout.
    struct Validation {
        handle: Handle,
        pool: Arc<Pool>,
        current_machine: Uuid,
        connect: HubConnector,
        project: String,
        project_id: Uuid,
        /// The checkout the plan is read from, its landing roots, and its symbol scope.
        root: PathBuf,
        /// Relative to `root`, or absolute.
        plan_file: PathBuf,
        max_bytes: u64,
    }

    impl Validation {
        fn answer(self) -> Value {
            let root = self.root.as_path();
            // Python's `Path(root) / plan_file`: an absolute plan path is kept as given.
            let plan_path = root.join(&self.plan_file);
            let read = match read_plan_file(root, &self.plan_file, self.max_bytes) {
                Ok(read) => read,
                Err(outcome) => return plan_answer(&plan_path, &outcome),
            };
            let roots = read
                .checkout
                .and_then(|checkout| LandingRoots::verify(root, checkout));
            let ready = match self.handle.block_on(validate_plan_through_completion(
                &self.pool,
                self.project_id,
                &plan_path,
                &read.bytes,
                None,
                roots,
            )) {
                PlanCompletionOutcome::Ready(ready) => ready,
                PlanCompletionOutcome::Structural(errors) => {
                    return plan_answer(&plan_path, &PlanFileOutcome::Structural(&errors));
                }
                PlanCompletionOutcome::ExemptionsUnavailable(error) => {
                    return plan_answer(
                        &plan_path,
                        &PlanFileOutcome::ExemptionsUnavailable(&error),
                    );
                }
            };
            let context = ProjectContext {
                id: ContextValue::Text(self.project.clone()),
                project_path: ContextValue::Text(root.to_string_lossy().into_owned()),
                ..ProjectContext::default()
            };
            // An index that cannot be reached is no index: required validation then fails the plan,
            // and the connection is never named.
            let index = (self.connect)()
                .ok()
                .map(|client| HubSymbolIndex::new(client, self.current_machine));
            let validation = ready.validate(
                Some(&context),
                index.as_ref(),
                &PlanValidationOptions {
                    expected_project_id: Some(&self.project),
                    require_symbol_validation: true,
                    consumer_coverage_blocking: false,
                },
            );
            plan_answer(
                &plan_path,
                &PlanFileOutcome::Validated(&ready.structure, &validation),
            )
        }
    }
}
