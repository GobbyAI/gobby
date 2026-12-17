//! The stdio transport: launches a server's command and speaks MCP over its pipes.
//!
//! The child runs the launch [`super::launch_env::prepare`] gives, through gobby-core's
//! owned-child launcher: its environment is the MCP SDK's inherited variables and the spec's
//! expanded env, and no other daemon variable reaches it. Its stderr goes to the null device, so
//! nothing a server prints, a resolved value included, reaches the daemon's logs.

use std::time::Duration;

use gobby_core::child::{
    ChildSpec, EnvPolicy, OwnedChild, OwnerLoss, ProviderEnvironment, StdioSpec, StopLadder,
};
use rmcp::service::RunningService;
use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::{RoleClient, serve_client};

use super::launch_env::{Host, prepare};
use super::wire::ServerSpec;

/// How long a stopping server gets after SIGTERM, and after SIGKILL to be reaped.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// A connected server: its MCP session and the process tree that serves it.
pub(super) struct Launched {
    pub(super) service: RunningService<RoleClient, ()>,
    pub(super) child: OwnedChild,
}

pub(super) fn stop_ladder() -> StopLadder {
    StopLadder::graceful(STOP_GRACE, STOP_GRACE)
}

/// Starts `spec`'s command and completes the MCP initialize handshake. A failure carries no
/// detail, because launch errors can name spec values; a failed launch's child is stopped
/// when it is dropped.
pub(super) async fn launch(spec: &ServerSpec) -> Result<Launched, ()> {
    let owned = spec.clone();
    // The Chrome lookup reads the filesystem, so preparing runs off the async workers. A refused
    // hook fails here, before any process starts.
    let prepared = tokio::task::spawn_blocking(move || prepare(&owned, &Host::current()))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())?;
    let overlay: ProviderEnvironment = prepared
        .env
        .iter()
        .map(|(key, value)| (key.into(), value.into()))
        .collect();
    let directory = std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir());
    let child_spec = ChildSpec::new(&prepared.command, directory)
        .args(&prepared.args)
        .env(
            ProviderEnvironment::new(),
            EnvPolicy::Clear {
                allow: &[],
                overlay,
            },
        )
        .stop(stop_ladder())
        .stdin(StdioSpec::Piped)
        .stdout(StdioSpec::Piped)
        .stderr(StdioSpec::Null);
    let mut child = OwnedChild::spawn(child_spec, OwnerLoss::Survive)
        .await
        .map_err(|_| ())?;
    let (Some(stdin), Some(stdout)) = (child.take_stdin(), child.take_stdout()) else {
        return Err(());
    };
    let transport = AsyncRwTransport::<RoleClient, _, _>::new_client(stdout, stdin);
    let service = serve_client((), transport).await.map_err(|_| ())?;
    Ok(Launched { service, child })
}
