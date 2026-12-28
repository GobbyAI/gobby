//! The stdio transport: launches a server's command and speaks MCP over its pipes.
//!
//! The child runs the launch [`super::launch_env::prepare`] gives, through gobby-core's
//! owned-child launcher: its environment is the MCP SDK's inherited variables and the spec's
//! expanded env, and no other daemon variable reaches it. It runs under the private child
//! watchdog that [`PoolConfig::watchdog_host`] hosts, so its whole tree is stopped when the pool's
//! process dies, however it dies. Its stderr is appended to [`PoolConfig::server_log`], which is
//! owner-only because a server may print a resolved value there; off Unix it is discarded.

use std::io;
use std::path::Path;
use std::time::Duration;

use gobby_core::child::{
    ChildSpec, EnvPolicy, OwnedChild, OwnerLoss, ProviderEnvironment, StdioSpec, StopLadder,
    Watchdog,
};
use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::{RoleClient, serve_client};

use super::launch_env::{Host, Prepared, prepare};
use super::wire::ServerSpec;
use super::{Launched, PoolConfig};

/// How long a stopping server gets after SIGTERM, and after SIGKILL to be reaped.
const STOP_GRACE: Duration = Duration::from_secs(5);

pub(super) fn stop_ladder() -> StopLadder {
    StopLadder::graceful(STOP_GRACE, STOP_GRACE)
}

/// Starts `spec`'s command and completes the MCP initialize handshake. A failure carries no
/// detail, because launch errors can name spec values; a failed launch's child is stopped
/// when it is dropped.
pub(super) async fn launch(spec: &ServerSpec, config: &PoolConfig) -> Result<Launched, ()> {
    let owned = spec.clone();
    let log = config.server_log.clone();
    // Admission and launch preparation touch the filesystem, off the async workers.
    let (prepared, log) = tokio::task::spawn_blocking(move || {
        prepare_with_log(&log, || prepare(&owned, &Host::current()))
    })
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
        .stderr(log);
    let loss = OwnerLoss::ReapTree {
        watchdog: Watchdog::new(&config.watchdog_host),
    };
    let mut child = OwnedChild::spawn(child_spec, loss).await.map_err(|_| ())?;
    let (Some(stdin), Some(stdout)) = (child.take_stdin(), child.take_stdout()) else {
        return Err(());
    };
    let transport = AsyncRwTransport::<RoleClient, _, _>::new_client(stdout, stdin);
    let service = serve_client((), transport).await.map_err(|_| ())?;
    Ok(Launched {
        service,
        child: Some(child),
    })
}

/// Admit the log before preparing any config file. Serialize log inspection and publication
/// so concurrent launches cannot send stderr to a private inode a peer has just replaced.
#[cfg(unix)]
fn prepare_with_log(
    path: &Path,
    prepare: impl FnOnce() -> io::Result<Prepared>,
) -> io::Result<(Prepared, StdioSpec)> {
    use std::os::unix::fs::MetadataExt as _;
    use std::sync::Mutex;

    use rustix::fs::OFlags;

    use super::launch_files::{LaunchDirectory, publish_private_file};

    static SERVER_LOG: Mutex<()> = Mutex::new(());
    let _guard = SERVER_LOG
        .lock()
        .map_err(|_| io::Error::other("stdio log admission unavailable"))?;
    let refused = || io::Error::from(io::ErrorKind::PermissionDenied);
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(refused());
    };
    let directory = LaunchDirectory::inspect(parent)?;
    let existing = directory.existing_file(name, OFlags::WRONLY | OFlags::APPEND)?;
    let log = match existing {
        Some(file) => match file.metadata()?.mode() & 0o077 {
            0 => Some(file),
            0o004 | 0o040 | 0o044 => None,
            _ => return Err(refused()),
        },
        None => None,
    };
    let prepared = prepare()?;
    let directory = directory.make_private()?;
    let log = match log {
        Some(file) => file,
        None => publish_private_file(&directory, name, &[])?,
    };
    Ok((prepared, StdioSpec::File(log)))
}

/// This platform has no owner-only log check, so discard the child's stderr.
#[cfg(not(unix))]
fn prepare_with_log(
    _path: &Path,
    prepare: impl FnOnce() -> io::Result<Prepared>,
) -> io::Result<(Prepared, StdioSpec)> {
    Ok((prepare()?, StdioSpec::Null))
}
