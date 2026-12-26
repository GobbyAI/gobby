use std::io;

use super::{check_unit, Backend, CheckedDaemonIdentity, Manager, ServicePaths};

#[derive(Debug, PartialEq, Eq)]
enum UnitDisposition {
    Installed,
    Absent,
}

fn post_exit_disposition(
    paths: &ServicePaths,
    backend: Backend,
    _stopped: &CheckedDaemonIdentity,
    _manager: &mut Manager<'_>,
) -> io::Result<UnitDisposition> {
    // The installed-unit path currently rejects a missing unit before any manager call.
    check_unit(backend, &paths.unit(backend), paths)?
        .map(|_| UnitDisposition::Installed)
        .ok_or(io::ErrorKind::NotFound.into())
}

#[cfg(test)]
mod tests;
