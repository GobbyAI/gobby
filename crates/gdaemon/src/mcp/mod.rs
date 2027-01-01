//! The native `/mcp` gateway: per-tool backend routing and the policy seam
//! every Native dispatch passes through (docs/contracts/internal-mcp.md).

use std::net::SocketAddr;
use std::sync::Arc;

use crate::front_door::FrontDoorState;
use crate::front_door::auth::AuthState;
use crate::front_door::health::BackendState;
use crate::front_door::internal_call::InternalCaller;
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::startup::StartForm;
use compat_client::{CALL_REPLY_MAX_BYTES, CompatClient, LARGE_REPLY_PERMITS};
use completion::Completion;
use dispatch::{PostDispatch, PreDispatch};
use gobby_core::postgres_pool::Pool;
use preflight::{Preflight, WorkerHandle};
use proxy_backend::ProxyBackend;

/// The policy bound by the production gateway constructor.
pub fn serve_policy<C: WorkerChannel + Send + 'static>(
    worker: WorkerHandle<C>,
) -> Option<Arc<dyn PreDispatch>> {
    Some(Arc::new(Preflight::new(worker)))
}

/// The worker-backed completion pipeline for compatibility dispatch.
pub fn serve_completion<C: WorkerChannel + Send + 'static>(
    worker: WorkerHandle<C>,
    pool: Arc<Pool>,
) -> Arc<dyn PostDispatch> {
    Arc::new(Completion::new(worker, pool))
}

/// The Proxy backend bound by the production gateway constructor: the resolving policy
/// over the worker exchange, and `client` to the compatibility endpoint.
pub fn serve_proxy<C: WorkerChannel + Send + 'static>(
    worker: WorkerHandle<C>,
    client: CompatClient,
) -> Arc<ProxyBackend> {
    Arc::new(ProxyBackend::new(
        Arc::new(Preflight::resolving(worker)),
        client,
    ))
}

/// The production endpoint client: the internal caller to the backend at `target`, over a
/// proxy client built for `form`, proving the front door with `auth`'s secret.
pub fn serve_compat_client(
    target: SocketAddr,
    auth: Arc<AuthState>,
    form: StartForm,
) -> CompatClient {
    let mut state = FrontDoorState::new(target, BackendState::Down, auth);
    state.client = crate::front_door::proxy::client_for(form);
    CompatClient::new(
        InternalCaller::new(state),
        CALL_REPLY_MAX_BYTES,
        LARGE_REPLY_PERMITS,
    )
}

mod argument_check;
pub mod authority;
pub mod bridge;
pub mod call_tool;
pub mod caller_sessions;
pub mod cancel;
pub mod compare;
pub mod compat_client;
pub mod completion;
pub mod confined_lists;
pub mod discovery;
pub mod dispatch;
mod error_code;
pub mod external;
pub mod guards;
pub mod in_process;
pub mod intercept;
mod invoked;
pub mod leases;
mod listed_servers;
mod metrics;
mod native_tools;
pub mod oauth;
pub(crate) mod operations;
pub mod preflight;
#[cfg(all(test, unix))]
pub(crate) mod projection_inventory_fixture;
pub mod proxy_backend;
mod py_text;
pub mod registry;
pub mod registry_hook;
mod request_budget;
#[cfg(test)]
pub(crate) use request_budget::assert_known_cutoff_wire;
pub mod resolve;
mod resource;
pub mod rest;
pub(crate) mod rest_shapes;
mod rest_timing;
mod results;
pub mod routing;
pub mod runtime;
mod status;
pub use status::StatusPorts;
pub(crate) mod server_inventory;
pub mod session;
pub mod session_argument;
pub mod surface;
pub mod task_close_candidate;
pub(crate) mod tool_discovery;
pub mod variable_doors;
mod worker_ingress;
pub mod ws_call;
