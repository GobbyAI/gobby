use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Output, Stdio};
use std::time::Duration;

use gobby_core::service_manager::{LAUNCHCTL, SYSTEMCTL, launchd_domain, local_systemd_runtime};
use serde_json::{Map, Value};
use thiserror::Error;
use tokio::process::Command;

use crate::node_setup::config::{NodeSetupConfigError, service_command_timeout};

use super::paths::replace_definition;
use super::{NodeService, ServiceBackend};

const NODE_LABEL: &str = "com.gobby.node";
const NODE_UNIT: &str = "gobby-node.service";
const SYSTEMD_GUIDANCE: &str = ". Run from a login with a systemd user manager. The service commands are `systemctl --user daemon-reload`, `systemctl --user enable gobby-node.service`, and `systemctl --user restart gobby-node.service`";

/// Whether systemd is configured to keep this user's services running after logout.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LingerStatus {
    NotApplicable,
    Enabled,
    Disabled,
    Unknown,
}

#[derive(Debug, Error)]
pub enum ServiceInstallError {
    #[error(transparent)]
    Config(#[from] NodeSetupConfigError),
    #[error("the requested node service manager is unavailable on this platform")]
    UnsupportedBackend,
    #[error("could not install the node service file {path}: {source}")]
    Write {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("could not run {operation} for {unit}: {source}{guidance}")]
    Run {
        unit: PathBuf,
        operation: &'static str,
        #[source]
        source: io::Error,
        guidance: &'static str,
    },
    #[error("{operation} failed for {unit} ({status}){guidance}")]
    Command {
        unit: PathBuf,
        operation: &'static str,
        status: ExitStatus,
        guidance: &'static str,
    },
}

pub(super) enum BackendProgram<'a> {
    Launchd {
        launchctl: &'a Path,
        domain: &'a str,
    },
    Systemd {
        systemctl: &'a Path,
        loginctl: &'a Path,
        user: &'a str,
        runtime_dir: Option<&'a Path>,
    },
}

impl NodeService {
    /// Replace the unit and start it in the operator's current user service manager.
    /// The caller holds the node install lock and supplies trusted effective values.
    pub async fn install(
        &self,
        user: &str,
        active_values: Option<&Map<String, Value>>,
    ) -> Result<LingerStatus, ServiceInstallError> {
        let command_timeout = service_command_timeout(active_values)?;
        let domain;
        let runtime_dir;
        let program = match self.backend {
            ServiceBackend::Launchd if cfg!(target_os = "macos") => {
                domain = launchd_domain();
                BackendProgram::Launchd {
                    launchctl: Path::new(LAUNCHCTL),
                    domain: &domain,
                }
            }
            ServiceBackend::Systemd if cfg!(target_os = "linux") => {
                (runtime_dir, _) =
                    local_systemd_runtime(|key| std::env::var_os(key)).map_err(|source| {
                        ServiceInstallError::Run {
                            unit: self.unit_path.clone(),
                            operation: "systemctl --user",
                            source,
                            guidance: SYSTEMD_GUIDANCE,
                        }
                    })?;
                BackendProgram::Systemd {
                    systemctl: Path::new(SYSTEMCTL),
                    loginctl: Path::new("/usr/bin/loginctl"),
                    user,
                    runtime_dir: Some(&runtime_dir),
                }
            }
            _ => return Err(ServiceInstallError::UnsupportedBackend),
        };
        install_with(self, program, command_timeout).await
    }
}

pub(super) async fn install_with(
    service: &NodeService,
    program: BackendProgram<'_>,
    timeout: Duration,
) -> Result<LingerStatus, ServiceInstallError> {
    write_definition(service).await?;
    match program {
        BackendProgram::Launchd { launchctl, domain } => {
            let target = format!("{domain}/{NODE_LABEL}");
            let bootout = run(
                service,
                launchctl,
                "launchctl bootout",
                &[OsStr::new("bootout"), OsStr::new(&target)],
                None,
                timeout,
            )
            .await?;
            if !unloaded(&bootout) {
                check(service, "launchctl bootout", &bootout)?;
            }
            let bootstrap = run(
                service,
                launchctl,
                "launchctl bootstrap",
                &[
                    OsStr::new("bootstrap"),
                    OsStr::new(domain),
                    service.unit_path.as_os_str(),
                ],
                None,
                timeout,
            )
            .await?;
            check(service, "launchctl bootstrap", &bootstrap)?;
            Ok(LingerStatus::NotApplicable)
        }
        BackendProgram::Systemd {
            systemctl,
            loginctl,
            user,
            runtime_dir,
        } => {
            for (operation, args) in [
                (
                    "systemctl --user daemon-reload",
                    &["--user", "daemon-reload"][..],
                ),
                (
                    "systemctl --user enable",
                    &["--user", "enable", NODE_UNIT][..],
                ),
                (
                    "systemctl --user restart",
                    &["--user", "restart", NODE_UNIT][..],
                ),
            ] {
                let args: Vec<_> = args.iter().map(OsStr::new).collect();
                let output =
                    run(service, systemctl, operation, &args, runtime_dir, timeout).await?;
                check(service, operation, &output)?;
            }
            Ok(query_linger(loginctl, user, timeout).await)
        }
    }
}

async fn write_definition(service: &NodeService) -> Result<(), ServiceInstallError> {
    let path = service.unit_path.clone();
    let bytes = service.contents.as_bytes().to_vec();
    let log_dir = service.log_dir.clone();
    tokio::task::spawn_blocking(move || replace_definition(&path, &bytes, log_dir.as_deref()))
        .await
        .map_err(io::Error::other)
        .and_then(|result| result)
        .map_err(|source| ServiceInstallError::Write {
            path: service.unit_path.clone(),
            source,
        })
}

async fn run(
    service: &NodeService,
    program: &Path,
    operation: &'static str,
    args: &[&OsStr],
    runtime_dir: Option<&Path>,
    timeout: Duration,
) -> Result<Output, ServiceInstallError> {
    command_output(program, args, runtime_dir, timeout)
        .await
        .map_err(|source| ServiceInstallError::Run {
            unit: service.unit_path.clone(),
            operation,
            source,
            guidance: guidance(service.backend),
        })
}

async fn command_output(
    program: &Path,
    args: &[&OsStr],
    runtime_dir: Option<&Path>,
    timeout: Duration,
) -> io::Result<Output> {
    let mut command = Command::new(program);
    command
        .args(args)
        .env_clear()
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    if let Some(directory) = runtime_dir {
        command.env("XDG_RUNTIME_DIR", directory);
    }
    tokio::time::timeout(timeout, command.output())
        .await
        .map_err(|_| io::ErrorKind::TimedOut)?
}

fn unloaded(output: &Output) -> bool {
    let message = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
    message.contains("no such process")
        || message.contains("could not find service")
        || message.contains("could not find specified service")
        || message.contains("service is not loaded")
        || message.contains("service not found")
}

fn check(
    service: &NodeService,
    operation: &'static str,
    output: &Output,
) -> Result<(), ServiceInstallError> {
    if output.status.success() {
        return Ok(());
    }
    Err(ServiceInstallError::Command {
        unit: service.unit_path.clone(),
        operation,
        status: output.status,
        guidance: guidance(service.backend),
    })
}

fn guidance(backend: ServiceBackend) -> &'static str {
    match backend {
        ServiceBackend::Launchd => "",
        ServiceBackend::Systemd => SYSTEMD_GUIDANCE,
    }
}

async fn query_linger(program: &Path, user: &str, timeout: Duration) -> LingerStatus {
    let args = ["show-user", "--property=Linger", "--", user].map(OsStr::new);
    match command_output(program, &args, None, timeout).await {
        Ok(output) if output.status.success() => {
            match String::from_utf8_lossy(&output.stdout).trim() {
                "Linger=yes" => LingerStatus::Enabled,
                "Linger=no" => LingerStatus::Disabled,
                _ => LingerStatus::Unknown,
            }
        }
        _ => LingerStatus::Unknown,
    }
}
