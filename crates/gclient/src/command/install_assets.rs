//! The compose files and other assets that a datastore install writes.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};

use gobby_core::files_home::{held_folder::HeldFolder, FilesHomeError};
use serde_json::Value;

use super::gdaemon_exec::Gdaemon;
use super::operator::OperatorOutput;
use super::operator_dispatch::OperatorContext;

#[cfg(all(test, unix))]
#[path = "install_assets/stack_tests.rs"]
mod stack_tests;

const SERVICES_DIRECTORY: &str = "services";
const COMPOSE: &[u8] = include_bytes!("../../assets/install/docker-compose.services.yml");
const POSTGRES: &[(&str, &[u8])] = &[
    (
        "Dockerfile",
        include_bytes!("../../assets/install/postgres-pgsearch/Dockerfile"),
    ),
    (
        "version.json",
        include_bytes!("../../assets/install/postgres-pgsearch/version.json"),
    ),
];
const INITDB: &[(&str, &[u8])] = &[
    (
        "01-pg_search.sql",
        include_bytes!("../../assets/install/postgres-pgsearch/initdb.d/01-pg_search.sql"),
    ),
    (
        "02-pgaudit.sql",
        include_bytes!("../../assets/install/postgres-pgsearch/initdb.d/02-pgaudit.sql"),
    ),
    (
        "03-pgcrypto.sql",
        include_bytes!("../../assets/install/postgres-pgsearch/initdb.d/03-pgcrypto.sql"),
    ),
];

pub(super) async fn install(
    context: &OperatorContext,
    profile: &str,
    port: Option<u16>,
) -> OperatorOutput {
    let Some(home) = context.gobby_home.to_str() else {
        return failure("The Gobby home path is not valid Unicode.");
    };
    let daemon = match prepare_install(context, home).await {
        Ok(daemon) => daemon,
        Err(output) => return output,
    };
    run_datastore(
        &daemon,
        home,
        &managed_services_assets(&context.gobby_home),
        profile,
        port,
        false,
    )
    .await
}

async fn prepare_install(context: &OperatorContext, home: &str) -> Result<Gdaemon, OperatorOutput> {
    let daemon = context
        .gdaemon()
        .map_err(|_| failure("The managed-service preflight could not start gdaemon."))?;
    match daemon
        .run(
            ["managed-services", "refusal", "--install"],
            &[("GOBBY_HOME", home)],
        )
        .await
    {
        Ok(0) => {}
        Ok(_) => {
            return Err(OperatorOutput {
                exit: 1,
                ..OperatorOutput::default()
            });
        }
        Err(_) => return Err(failure("The managed-service preflight could not run.")),
    }
    write_assets(&context.gobby_home).map_err(|error| {
        failure(&format!(
            "Could not install managed-service assets: {error}"
        ))
    })?;
    Ok(daemon)
}

async fn run_datastore(
    daemon: &Gdaemon,
    home: &str,
    assets: &Path,
    profile: &str,
    port: Option<u16>,
    prepare_config_schema: bool,
) -> OperatorOutput {
    let mut arguments: Vec<OsString> = ["managed-services", "install", profile, "--assets"]
        .into_iter()
        .map(OsString::from)
        .collect();
    arguments.push(assets.as_os_str().to_owned());
    if let Some(port) = port {
        arguments.extend(["--port".into(), port.to_string().into()]);
    }
    if prepare_config_schema {
        arguments.push("--prepare-config-schema".into());
    }
    match daemon.run(arguments, &[("GOBBY_HOME", home)]).await {
        Ok(exit) => OperatorOutput {
            exit,
            ..OperatorOutput::default()
        },
        Err(_) => failure("The managed-service installer could not run."),
    }
}

/// Provisions the local installer stack before the full installer continues.
pub async fn install_required_stack(
    context: &OperatorContext,
    container_restarts: bool,
) -> OperatorOutput {
    let Some(home) = context.gobby_home.to_str() else {
        return failure("The Gobby home path is not valid Unicode.");
    };
    let daemon = match prepare_install(context, home).await {
        Ok(daemon) => daemon,
        Err(output) => return output,
    };
    let assets = managed_services_assets(&context.gobby_home);
    let postgres = run_datastore(&daemon, home, &assets, "postgres", None, true).await;
    if postgres.exit != 0 {
        return postgres;
    }
    let mut qdrant = run_datastore(&daemon, home, &assets, "qdrant", None, false).await;
    let falkordb = run_datastore(&daemon, home, &assets, "falkordb", None, false).await;
    if qdrant.exit != 0 || falkordb.exit != 0 {
        qdrant.exit = qdrant.exit.max(falkordb.exit);
        qdrant.stdout.push_str(&falkordb.stdout);
        qdrant.stderr.push_str(&falkordb.stderr);
        return qdrant;
    }
    let policy = if container_restarts {
        "unless-stopped"
    } else {
        "no"
    };
    let arguments = ["managed-services", "restart-policy", policy, "--assets"]
        .map(OsString::from)
        .into_iter()
        .chain([assets.into_os_string()]);
    match daemon.run(arguments, &[("GOBBY_HOME", home)]).await {
        Ok(exit) => OperatorOutput {
            exit,
            ..OperatorOutput::default()
        },
        Err(_) => failure("The managed-service restart policy could not be applied."),
    }
}

pub(super) async fn status(
    context: &OperatorContext,
    profile: &str,
) -> Result<Value, OperatorOutput> {
    let home = context
        .gobby_home
        .to_str()
        .ok_or_else(|| failure("The Gobby home path is not valid Unicode."))?;
    let daemon = context.gdaemon().map_err(OperatorOutput::from_error)?;
    let unavailable = || failure("Could not read managed-service status.");
    let reply = daemon
        .read(["status-read"], &[("GOBBY_HOME", home)])
        .await
        .map_err(|_| unavailable())?;
    if reply.exit != 0 {
        return Err(unavailable());
    }
    let mut report = serde_json::from_slice::<Value>(&reply.stdout).map_err(|_| unavailable())?;
    let section = report.get_mut(profile).ok_or_else(unavailable)?.take();
    if section.is_object() {
        Ok(section)
    } else {
        Err(unavailable())
    }
}

pub(super) fn managed_services_assets(home: &Path) -> PathBuf {
    home.join(SERVICES_DIRECTORY)
}

fn write_assets(path: &Path) -> Result<(), FilesHomeError> {
    let home = match HeldFolder::hold(path) {
        Err(FilesHomeError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
            let parent = path.parent().ok_or(FilesHomeError::InvalidPath)?;
            let name = path.file_name().ok_or(FilesHomeError::InvalidPath)?;
            folder(&HeldFolder::hold(parent)?, name)?
        }
        result => result?,
    };
    let services = folder(&home, OsStr::new(SERVICES_DIRECTORY))?;
    let postgres = folder(&services, OsStr::new("postgres-pgsearch"))?;
    let initdb = folder(&postgres, OsStr::new("initdb.d"))?;
    for (name, content) in POSTGRES {
        postgres.replace_file(OsStr::new(name), content)?;
    }
    for (name, content) in INITDB {
        initdb.replace_file(OsStr::new(name), content)?;
    }
    services.replace_file(OsStr::new("docker-compose.services.yml"), COMPOSE)
}

fn folder(parent: &HeldFolder, name: &OsStr) -> Result<HeldFolder, FilesHomeError> {
    match parent.folder(name) {
        Err(FilesHomeError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
            match parent.create_private_folder(name) {
                Err(FilesHomeError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists => {
                    parent.folder(name)
                }
                result => result,
            }
        }
        result => result,
    }
}

fn failure(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        stderr: format!("Error: {message}\n"),
        ..OperatorOutput::default()
    }
}
