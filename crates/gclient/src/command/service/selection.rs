use std::io;
use std::path::{Path, PathBuf};

use super::{check_unit, Backend, Manager, ManagerRoute, OperatorContext, ServicePaths, UNIT_HOME};

pub(in crate::command) enum StartRoute {
    Direct,
    DifferentConfig,
    Service,
}

pub(in crate::command) enum RestartRoute {
    Normal,
    Direct { incumbent: Option<PathBuf> },
}

fn different_config(paths: &ServicePaths, bootstrap: &Path) -> bool {
    paths
        .config_path
        .as_deref()
        .is_some_and(|path| path != bootstrap)
}

pub(super) fn require_selected(paths: &ServicePaths, bootstrap: &Path) -> io::Result<()> {
    if different_config(paths, bootstrap) {
        return Err(io::Error::other(
            "The installed service uses a different configuration",
        ));
    }
    Ok(())
}

pub(in crate::command) fn installed_for_start(context: &OperatorContext) -> io::Result<StartRoute> {
    let Some(backend) = Backend::host() else {
        return Ok(StartRoute::Direct);
    };
    let paths = ServicePaths::host(context).ok_or_else(|| io::Error::other("Missing home"))?;
    let unit = paths.unit(backend);
    if paths.config_path.is_none() {
        return Ok(if unit.try_exists()? {
            StartRoute::Service
        } else {
            StartRoute::Direct
        });
    }
    Ok(match check_unit(backend, &unit, &paths)? {
        None => StartRoute::Direct,
        Some(unit) if different_config(&paths, &unit.bootstrap) => StartRoute::DifferentConfig,
        Some(_) => StartRoute::Service,
    })
}

pub(in crate::command) async fn restart_route(
    context: &OperatorContext,
) -> io::Result<RestartRoute> {
    if context.config_path.is_none() {
        return Ok(RestartRoute::Normal);
    }
    let Some(backend) = Backend::host() else {
        return Ok(RestartRoute::Normal);
    };
    let paths = ServicePaths::host(context).ok_or_else(|| io::Error::other("Missing home"))?;
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let unit = paths.unit(backend);
        let Some(snapshot) = check_unit(backend, &unit, &paths)? else {
            return Ok(RestartRoute::Normal);
        };
        if !different_config(&paths, &snapshot.bootstrap) {
            return Ok(RestartRoute::Normal);
        }
        let route = ManagerRoute::admit(backend)?;
        let mut manager = |program: &Path, args: &[&std::ffi::OsStr]| {
            runtime.block_on(route.output(program, args))
        };
        checked_direct_restart(backend, &paths, &unit, &snapshot.text, &mut manager)
    })
    .await
    .map_err(io::Error::other)?
}

pub(super) fn checked_direct_restart(
    backend: Backend,
    paths: &ServicePaths,
    unit: &Path,
    initial: &str,
    manager: &mut Manager<'_>,
) -> io::Result<RestartRoute> {
    let job = loaded(backend, unit, paths, Some(initial), manager)?;
    let incumbent = match job {
        Some(job) if backend.state(manager)? == "running" => Some(job.bootstrap),
        _ => None,
    };
    Ok(RestartRoute::Direct { incumbent })
}

pub(super) struct LoadedRoute {
    pub(super) pid_file: PathBuf,
    pub(super) bootstrap: PathBuf,
}

pub(super) fn loaded(
    backend: Backend,
    unit: &Path,
    paths: &ServicePaths,
    initial: Option<&str>,
    manager: &mut Manager<'_>,
) -> io::Result<Option<LoadedRoute>> {
    let unchanged = || {
        let current = check_unit(backend, unit, paths)?;
        if current.as_ref().map(|unit| unit.text.as_str()) == initial {
            Ok(())
        } else {
            Err(io::Error::other(UNIT_HOME))
        }
    };
    unchanged()?;
    let loaded = backend.loaded_home(manager)?;
    unchanged()?;
    loaded
        .map(|home| {
            let pid_file = home.pid_file(paths)?;
            let bootstrap = home.bootstrap_path(&pid_file);
            Ok(LoadedRoute {
                pid_file,
                bootstrap,
            })
        })
        .transpose()
}
