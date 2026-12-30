//! Dormant launch of an admitted hub attempt on this machine's native terminal host, in place
//! of the worker operation. The attempt's terminal row already exists and is pending.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use gobby_core::route_family::BoxFut;
use gobby_terminals::local_spawn::{
    Dial, Launching, LocalSpawn, LocalSpawner, SpawnOutcome, ThemeSource,
};
use serde_json::{Map, Value};
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use super::HubLaunchReply;
use super::composition::{
    AdmittedLaunch, LaunchIdentity, LaunchOutcome, LaunchReceipt, LaunchRoute, dispatch_launch,
};
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::WorkerOpClient;
use crate::nodes::agents::provider_env::native_env_policy;
use crate::nodes::registry::Registry;

/// Runs one launch to its end on the native terminal host.
pub trait NativeRuntime: Send + Sync {
    fn launch(&self, spawn: LocalSpawn) -> BoxFut<'_, SpawnOutcome>;
}

impl<D: Dial> NativeRuntime for LocalSpawner<D> {
    fn launch(&self, spawn: LocalSpawn) -> BoxFut<'_, SpawnOutcome> {
        Box::pin(LocalSpawner::launch(self, spawn))
    }
}

/// Selects native launches on this machine. A daemon without this extension uses the worker.
#[derive(Default)]
pub struct NativeLaunches {
    launching: Launching,
    runtime: Mutex<Option<Arc<dyn NativeRuntime>>>,
}

impl NativeLaunches {
    /// The running launches, shared by the spawner and the settler.
    pub fn launching(&self) -> Launching {
        self.launching.clone()
    }

    /// Set by the owner of the terminal host while it runs.
    pub fn bind(&self, runtime: Option<Arc<dyn NativeRuntime>>) {
        *self.runtime.lock().unwrap_or_else(PoisonError::into_inner) = runtime;
    }

    pub fn runtime(&self) -> Option<Arc<dyn NativeRuntime>> {
        self.runtime
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// Launches once on the admitted machine: here through `native` if it is selected, else
/// through the worker. A selected but unbound host never falls back to the worker.
pub async fn route_launch<C: WorkerChannel + Send + 'static>(
    native: Option<(&NativeLaunches, Surroundings<'_>)>,
    worker: Option<&WorkerOpClient<C>>,
    nodes: &Registry,
    hub_machine: Uuid,
    launch: AdmittedLaunch<'_>,
    deadline: Instant,
) -> LaunchReceipt {
    if let Some((native, surroundings)) = native
        && matches!(launch.route, LaunchRoute::Hub(_))
    {
        return match native.runtime() {
            Some(runtime) => {
                launch_natively(&*runtime, hub_machine, launch, surroundings, deadline).await
            }
            None => LaunchReceipt {
                identity: launch.identity,
                outcome: LaunchOutcome::NotDispatched,
            },
        };
    }
    match worker {
        Some(worker) => dispatch_launch(worker, nodes, hub_machine, launch, deadline).await,
        None => LaunchReceipt {
            identity: launch.identity,
            outcome: LaunchOutcome::NotDispatched,
        },
    }
}

/// What the worker reads for itself and a native launch is given.
pub struct Surroundings<'a> {
    /// This daemon's own environment.
    pub ambient: &'a BTreeMap<String, String>,
    pub theme_from: Option<ThemeSource>,
}

/// Launches once, with the same receipt as [`super::composition::dispatch_launch`].
pub async fn launch_natively(
    runtime: &dyn NativeRuntime,
    hub_machine: Uuid,
    launch: AdmittedLaunch<'_>,
    surroundings: Surroundings<'_>,
    deadline: Instant,
) -> LaunchReceipt {
    let AdmittedLaunch { identity, route } = launch;
    let outcome = match local_spawn(&identity, route, hub_machine, surroundings) {
        Some(spawn) if Instant::now() < deadline => {
            let terminal_id = spawn.terminal_id;
            match timeout_at(deadline, runtime.launch(spawn)).await {
                Ok(outcome) => answer(&identity, terminal_id, outcome),
                Err(_) => LaunchOutcome::InDoubt,
            }
        }
        _ => LaunchOutcome::NotDispatched,
    };
    LaunchReceipt { identity, outcome }
}

/// The process of a launch for this machine; `None` if the request is not the admitted one.
fn local_spawn(
    identity: &LaunchIdentity,
    route: LaunchRoute<'_>,
    hub_machine: Uuid,
    surroundings: Surroundings<'_>,
) -> Option<LocalSpawn> {
    let LaunchRoute::Hub(request) = route else {
        return None;
    };
    let admitted = identity.machine_id == hub_machine
        && request.machine_id == hub_machine.to_string()
        && identity.matches_payload(
            request.project_id,
            request.agent_run_id,
            request.child_session_id,
            Some(request.parent_session_id),
            request.retry_terminal_id,
        )
        && request
            .argv
            .first()
            .is_some_and(|program| !program.is_empty());
    if !admitted {
        return None;
    }
    let policy = native_env_policy(request.auth_cli, request.env.clone(), surroundings.ambient);
    let mut argv = policy.argv_prefix;
    argv.extend_from_slice(request.argv);
    Some(LocalSpawn {
        terminal_id: identity.terminal_id?,
        argv,
        cwd: request.cwd.to_owned(),
        env: policy.env,
        clear_env: true,
        cols: 80,
        rows: 24,
        theme_from: surroundings.theme_from,
    })
}

fn answer(identity: &LaunchIdentity, terminal_id: Uuid, outcome: SpawnOutcome) -> LaunchOutcome {
    let mut reply = HubLaunchReply {
        success: false,
        run_id: identity.run_id.to_string(),
        child_session_id: Some(identity.child_session_id.to_string()),
        status: "failed".into(),
        pid: None,
        backend: None,
        error: None,
        error_detail: None,
        message: None,
        codex_session_id: None,
        terminal_id: Some(terminal_id.to_string()),
        locator: None,
        retryable_infrastructure: false,
        prior_attempt: None,
    };
    match outcome {
        SpawnOutcome::Live {
            host_terminal_id,
            host_epoch,
            pid,
        } => {
            reply.success = true;
            // The run becomes active when its caller settles the start.
            reply.status = "pending".into();
            reply.pid = Some(pid);
            reply.backend = Some("native".into());
            reply.locator = Some(Map::from_iter([
                ("backend".to_owned(), Value::from("native")),
                ("frame_host_epoch".to_owned(), Value::from(host_epoch)),
                ("host_terminal_id".to_owned(), Value::from(host_terminal_id)),
            ]));
        }
        SpawnOutcome::Refused(reason) => reply.error = Some(reason),
        SpawnOutcome::InDoubt(reason) => {
            tracing::warn!(target: "gobby.daemon", %terminal_id, "a native launch is in doubt: {reason}");
            return LaunchOutcome::InDoubt;
        }
    }
    LaunchOutcome::HubReply(Box::new(reply))
}
