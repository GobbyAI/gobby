//! Candidate coordination tools and the lease-bound native delivery worker.
//!
//! Activation must replace the proxy tools and stop the Python delivery loop
//! before starting this worker. Candidate composition alone starts no worker.

use std::future::{Future, poll_fn};
use std::pin::pin;
use std::sync::Arc;
use std::task::Poll;

use gobby_agents::coordination_wait::tools::{self, WaitArguments, WaitCaller};
use gobby_agents::coordination_wait::worker;
use gobby_agents::messaging::{Mailbox, WakeDispatcher};
use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_core::postgres_pool::{FenceCapture, Pool, TransactionError};
use gobby_sessions::handoff_stage::headless_provider;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::oneshot;
use tokio::task::{JoinError, JoinHandle};
use uuid::Uuid;

use crate::family_start::FAMILY_STOP_BUDGET;

/// The one switch of the tools, the delivery worker and its ownership key.
pub(crate) const NATIVE_CUT: bool = false;

/// Absence is the worker baseline. Only a started delivery worker owns the waits.
pub(crate) enum WaitsOwner {
    Native,
    Unavailable(&'static str),
}

const WAIT_DESCRIPTION: &str = concat!(
    "Register a durable wait on another owner session, then yield the turn. Provide ",
    "exactly one condition: a unique coordination_key released by that owner's durable ",
    "coordination_release message to you with metadata.coordination_key, a nonempty ",
    "set of canonical session statuses, or reply=true for the next ordinary message ",
    "that owner sends you after this call. Omit owner_session with reply=true to wait ",
    "on the session that spawned you. Returns wait_id and waiting/terminal outcome. ",
    "Default timeout 900 seconds, maximum 3600. While waiting, repeating the same ",
    "owner and condition returns the original wait and expiry. After completion, ",
    "repeating the same owner and condition creates a new wait. Use a fresh key for ",
    "a separate keyed hold. Completion uses protected wake delivery. To yield while ",
    "your own provider background task runs (a background shell, monitor or workflow ",
    "that re-invokes you when it finishes), pass background_task_id=<the provider's ",
    "task id> and omit owner_session: the wait holds your turn until your next prompt ",
    "or the timeout."
);

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RegisterArgs {
    owner_session: Option<String>,
    coordination_key: Option<String>,
    statuses: Option<Vec<String>>,
    #[serde(default)]
    reply: bool,
    background_task_id: Option<String>,
    #[serde(default = "default_timeout")]
    timeout: f64,
    #[serde(default = "default_brief")]
    brief: bool,
}

fn default_timeout() -> f64 {
    WaitArguments::default().timeout
}

fn default_brief() -> bool {
    WaitArguments::default().brief
}

impl From<RegisterArgs> for WaitArguments {
    fn from(args: RegisterArgs) -> Self {
        Self {
            owner_session: args.owner_session,
            coordination_key: args.coordination_key,
            statuses: args.statuses,
            reply: args.reply,
            background_task_id: args.background_task_id,
            timeout: args.timeout,
            brief: args.brief,
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CancelArgs {
    wait_id: String,
}

/// The dormant native contribution to the existing `gobby-agents` server.
pub fn candidate_family(pool: Arc<Pool>) -> Box<dyn ToolFamily> {
    Box::new(CoordinationTools(pool))
}

struct CoordinationTools(Arc<Pool>);

impl ToolFamily for CoordinationTools {
    fn server(&self) -> ToolServer {
        let register_pool = Arc::clone(&self.0);
        let cancel_pool = Arc::clone(&self.0);
        ToolServer::new(
            super::SERVER,
            super::DESCRIPTION,
            vec![
                ToolDefinition::new(
                    "wait_for_coordination",
                    WAIT_DESCRIPTION,
                    move |context, args: RegisterArgs| {
                        let pool = Arc::clone(&register_pool);
                        async move { register(&pool, &context, args.into()).await }
                    },
                ),
                ToolDefinition::new(
                    "cancel_coordination_wait",
                    "Cancel your own durable coordination wait by wait_id; terminal outcomes persist.",
                    move |context, args: CancelArgs| {
                        let pool = Arc::clone(&cancel_pool);
                        async move { cancel(&pool, &context, &args.wait_id).await }
                    },
                ),
            ],
        )
    }
}

fn verified_session(context: &ToolContext) -> Option<(Uuid, Uuid)> {
    let (session_id, project_id) = match context.caller.as_ref()? {
        ToolCaller::Session {
            session_id,
            project_id,
            ..
        }
        | ToolCaller::Agent {
            session_id,
            project_id,
            ..
        } => (session_id, project_id),
        _ => return None,
    };
    let session = Uuid::parse_str(session_id).ok()?;
    let dispatch = Uuid::parse_str(context.session_id.as_deref()?).ok()?;
    let project = Uuid::parse_str(project_id).ok()?;
    (session == dispatch).then_some((session, project))
}

async fn register(
    pool: &Pool,
    context: &ToolContext,
    args: WaitArguments,
) -> Result<Value, ToolError> {
    let Some((session, project)) = verified_session(context) else {
        return tools::wait_for_coordination(pool, None, args)
            .await
            .map_err(|_| unavailable());
    };
    with_lease(pool, async {
        let provider = headless_provider(pool, session)
            .await
            .map_err(|_| unavailable())?;
        let caller = WaitCaller {
            session,
            project: Some(project),
            headless_provider: provider.as_deref(),
        };
        tools::wait_for_coordination(pool, Some(caller), args)
            .await
            .map_err(|_| unavailable())
    })
    .await
}

async fn cancel(pool: &Pool, context: &ToolContext, id: &str) -> Result<Value, ToolError> {
    let Some((session, _)) = verified_session(context) else {
        return tools::cancel_coordination_wait(pool, None, id)
            .await
            .map_err(|_| unavailable());
    };
    with_lease(pool, async {
        tools::cancel_coordination_wait(pool, Some(session), id)
            .await
            .map_err(|_| unavailable())
    })
    .await
}

async fn with_lease(
    pool: &Pool,
    operation: impl Future<Output = Result<Value, ToolError>>,
) -> Result<Value, ToolError> {
    let fence = FenceCapture::current_for(pool).unwrap_or_else(|| pool.capture_fence());
    fence
        .with_current_binding(pool, || ())
        .map_err(|_| unavailable())?;
    fence.scope(operation).await
}

fn unavailable() -> ToolError {
    super::execution_error("Coordination wait service unavailable".into())
}

/// Owns the candidate coordinator until daemon shutdown or lease loss.
pub struct DeliveryWorker {
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl DeliveryWorker {
    /// Start with the serving lease and the shared protected wake dispatcher.
    pub fn start(
        pool: Arc<Pool>,
        machine: Uuid,
        dispatcher: Arc<dyn WakeDispatcher>,
    ) -> Result<Self, TransactionError> {
        let fence = FenceCapture::current_for(&pool).unwrap_or_else(|| pool.capture_fence());
        fence.with_current_binding(&pool, || ())?;
        let fence = fence.with_own_flag();
        let mailbox = Arc::new(Mailbox::new(Arc::clone(&pool), dispatcher));
        let (stop, stopping) = oneshot::channel();
        let task = tokio::spawn(async move {
            let wake = move |notice: worker::CoordinationDelivery| {
                let mailbox = Arc::clone(&mailbox);
                async move { notice.deliver(&mailbox, machine).await }
            };
            let mut delivery = pin!(worker::run_until(&pool, machine, wake, async {
                let _ = stopping.await;
            }));
            // Wakes an idle worker, which nothing else polls.
            let mut replaced = pin!(fence.replaced());
            let lost = fence
                .clone()
                .scope(poll_fn(|cx| {
                    // Stop on local revocation even when the database has not advanced
                    // its epoch. The captured fence also guards each database commit.
                    if replaced.as_mut().poll(cx).is_ready()
                        || fence.refused()
                        || fence.with_current_binding(&pool, || ()).is_err()
                    {
                        return Poll::Ready(true);
                    }
                    let progress = delivery.as_mut().poll(cx);
                    if fence.refused() {
                        Poll::Ready(true)
                    } else {
                        progress.map(|()| false)
                    }
                }))
                .await;
            if lost {
                tracing::info!(target: "gobby", "Coordination wait delivery stopped after lease loss");
            }
        });
        Ok(Self {
            stop: Some(stop),
            task,
        })
    }

    /// Stop taking new work and allow a started delivery to finish within the family stop budget.
    pub async fn shutdown(mut self) -> Result<(), JoinError> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        match tokio::time::timeout(FAMILY_STOP_BUDGET, &mut self.task).await {
            Ok(outcome) => outcome,
            Err(_) => {
                self.task.abort();
                (&mut self.task).await
            }
        }
    }

    /// Wait for the worker to stop, reporting a task failure if it panicked.
    pub async fn join(mut self) -> Result<(), JoinError> {
        (&mut self.task).await
    }
}

impl Drop for DeliveryWorker {
    fn drop(&mut self) {
        self.task.abort();
    }
}
