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
use rmcp::service::RunningService;
use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::{RoleClient, serve_client};

use super::PoolConfig;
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
pub(super) async fn launch(spec: &ServerSpec, config: &PoolConfig) -> Result<Launched, ()> {
    let owned = spec.clone();
    let log = config.server_log.clone();
    // The Chrome lookup and the log open touch the filesystem, so they run off the async
    // workers. A refused hook fails here, before any process starts or the log is opened.
    let (prepared, log) = tokio::task::spawn_blocking(move || {
        let prepared = prepare(&owned, &Host::current())?;
        Ok::<_, io::Error>((prepared, open_server_log(&log)?))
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
    Ok(Launched { service, child })
}

/// Where a server's stderr goes: the server log, opened for appending and created when missing.
///
/// Its directory is held open while the log is opened below it. It must be a real directory of
/// this user that no one else can write, and is made private (0700) before the log is opened;
/// a missing one is created below an existing parent, which the caller trusts. The log must be a
/// regular file of this user with one link and no group or other permission, checked on the open
/// descriptor. A log others could read is refused, because a mode change revokes no open handle.
/// The open never waits: a FIFO is refused.
#[cfg(unix)]
fn open_server_log(path: &Path) -> io::Result<StdioSpec> {
    use std::fs::{DirBuilder, File, Permissions};
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};

    use gobby_core::held_directory;
    use rustix::fs::{Mode, OFlags, openat};

    let refused = || io::Error::from(io::ErrorKind::PermissionDenied);
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(refused());
    };
    match DirBuilder::new().mode(0o700).create(parent) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
        _ => {}
    }
    let directory = held_directory::open(parent)?;
    // SAFETY: geteuid takes no arguments and cannot fail.
    let user = unsafe { libc::geteuid() };
    let held = directory.metadata()?;
    if held.uid() != user || held.mode() & 0o022 != 0 {
        return Err(refused());
    }
    if held.mode() & 0o077 != 0 {
        directory.set_permissions(Permissions::from_mode(0o700))?;
    }
    let flags = OFlags::WRONLY
        | OFlags::APPEND
        | OFlags::CREATE
        | OFlags::NOFOLLOW
        | OFlags::NONBLOCK
        | OFlags::CLOEXEC;
    let log = File::from(openat(&directory, name, flags, Mode::RUSR | Mode::WUSR)?);
    let opened = log.metadata()?;
    if !opened.is_file()
        || opened.uid() != user
        || opened.nlink() != 1
        || opened.mode() & 0o077 != 0
    {
        return Err(refused());
    }
    Ok(StdioSpec::File(log))
}

/// Discards stderr: this platform has no owner-only check for the log yet, and a server may
/// print a resolved value.
#[cfg(not(unix))]
fn open_server_log(_path: &Path) -> io::Result<StdioSpec> {
    Ok(StdioSpec::Null)
}
