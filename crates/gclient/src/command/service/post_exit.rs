use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::process::Output;

use super::manager_route::ManagerRoute;
use super::{
    check_loaded, check_unit, claim_checked_stop, service_stop, Backend, CheckedDaemonIdentity,
    Manager, OperatorContext, ServicePaths, UNSETTLED_SERVICE_STOP,
};

#[derive(Debug, PartialEq, Eq)]
enum UnitDisposition {
    Installed,
    Absent,
}

pub(in crate::command) async fn stop_service_after_daemon_exit(
    context: &OperatorContext,
    stopped: &CheckedDaemonIdentity,
) -> io::Result<()> {
    let backend = Backend::host().ok_or_else(|| io::Error::other("Unsupported service manager"))?;
    let paths = ServicePaths::host(context).ok_or_else(|| io::Error::other("Missing home"))?;
    let runtime = tokio::runtime::Handle::current();
    let expected = stopped.clone();
    let disposition = tokio::task::spawn_blocking(move || {
        let route = ManagerRoute::admit(backend)?;
        let mut manager =
            |program: &Path, args: &[&OsStr]| runtime.block_on(route.output(program, args));
        post_exit_disposition(&paths, backend, &expected, &mut manager)
    })
    .await
    .map_err(io::Error::other)??;
    complete(disposition, || service_stop(context, stopped)).await
}

async fn complete(
    disposition: UnitDisposition,
    stop_installed: impl AsyncFnOnce() -> io::Result<()>,
) -> io::Result<()> {
    match disposition {
        UnitDisposition::Installed => stop_installed().await,
        UnitDisposition::Absent => Ok(()),
    }
}

fn post_exit_disposition(
    paths: &ServicePaths,
    backend: Backend,
    stopped: &CheckedDaemonIdentity,
    manager: &mut Manager<'_>,
) -> io::Result<UnitDisposition> {
    let unit = paths.unit(backend);
    if check_unit(backend, &unit, paths)?.is_some() {
        return Ok(UnitDisposition::Installed);
    }
    let mut checked_manager = |program: &Path, args: &[&OsStr]| {
        let reply = manager(program, args)?;
        validate_reply(backend, args, &reply)?;
        Ok(reply)
    };
    let mut require_absence = || {
        let loaded = check_loaded(backend, &unit, paths, None, &mut checked_manager)?;
        if loaded.is_some() {
            return Err(io::Error::other(
                "a loaded Gobby service has no installed unit file",
            ));
        }
        if matches!(backend, Backend::Systemd) {
            // LoadState describes unit configuration. An active service or a pending
            // start job can outlive its unit file.
            if !backend.stop_settled(&mut checked_manager)? {
                return Err(io::Error::other(
                    "the Gobby service may still be active or pending in systemd",
                ));
            }
            if check_unit(backend, &unit, paths)?.is_some() {
                return Err(io::Error::other(
                    "the Gobby service unit changed during stop",
                ));
            }
        }
        Ok(())
    };
    require_absence()?;
    let pid_file = paths.pid_file();
    let _claim = claim_checked_stop(&pid_file, Some(stopped)).map_err(|message| {
        let reason = if message == UNSETTLED_SERVICE_STOP {
            super::service_stop_hold_refusal(&pid_file)
        } else {
            message.to_owned()
        };
        io::Error::new(io::ErrorKind::WouldBlock, reason)
    })?;
    require_absence()?;
    Ok(UnitDisposition::Absent)
}

fn validate_reply(backend: Backend, args: &[&OsStr], reply: &Output) -> io::Result<()> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "cannot verify the service manager reply",
        )
    };
    let stdout = std::str::from_utf8(&reply.stdout).map_err(|_| invalid())?;
    let stderr = std::str::from_utf8(&reply.stderr).map_err(|_| invalid())?;
    if reply.status.code().is_none() {
        return Err(invalid());
    }
    if matches!(backend, Backend::Launchd) && !reply.status.success() {
        let target = args
            .get(1)
            .and_then(|arg| arg.to_str())
            .ok_or_else(invalid)?;
        let (domain, label) = target.rsplit_once('/').ok_or_else(invalid)?;
        let uid = domain.strip_prefix("gui/").ok_or_else(invalid)?;
        let absence = format!("Could not find service \"{label}\" in domain for user gui: {uid}");
        let stderr = stderr.strip_prefix("Bad request.\n").unwrap_or(stderr);
        if !stdout.trim().is_empty() || stderr.trim() != absence {
            return Err(invalid());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
