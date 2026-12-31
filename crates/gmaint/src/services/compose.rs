//! The deployed compose manifest, compose's command line and the health of its containers.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::Path;
use std::time::Duration;

use gobby_core::child::{CancelSignal, ChildError, ProviderEnvironment};
use gobby_core::files_home::{FilesHomeError, held_folder::HeldFolder};
use serde_yaml::Value;

use super::docker_guard::{Docker, DockerError, Invocation};
use super::environment::Profile;

/// The manifest's template in the assets directory.
pub const TEMPLATE: &str = "docker-compose.services.yml";
const DEFAULT_RESTART: &str = "restart: unless-stopped";
const MAX_DETAIL: usize = 200;

/// What [`reconcile`] did to the deployed manifest.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Reconciliation {
    pub refreshed: bool,
    pub had_deployed_manifest: bool,
    /// The services whose definition differs from the deployed one.
    pub changed_services: BTreeSet<String>,
}

/// Writes the template over a stale manifest. A restart policy that is switched off for every
/// service is the one deployed change that stays.
pub fn reconcile(template: &Path, manifest: &Path) -> Result<Reconciliation, String> {
    let read = |path: &Path| fs::read_to_string(path).map_err(|error| error.to_string());
    let template = read(template)?;
    let deployed = if manifest.exists() {
        Some(read(manifest)?)
    } else {
        None
    };
    reconcile_text(template, deployed, |current| {
        replace(manifest, current).map_err(|error| error.to_string())
    })
}

pub(super) fn reconcile_private(
    directory: &HeldFolder,
    template: &OsStr,
    manifest: &OsStr,
) -> Result<Reconciliation, String> {
    let template =
        read_private(directory, template)?.ok_or("the managed Compose template is missing")?;
    reconcile_text(template, read_private(directory, manifest)?, |current| {
        directory
            .replace_file(manifest, current.as_bytes())
            .map_err(|error| error.to_string())
    })
}

fn read_private(directory: &HeldFolder, name: &OsStr) -> Result<Option<String>, String> {
    match directory.open(name) {
        Ok(mut file) => {
            let mut text = String::new();
            file.read_to_string(&mut text)
                .map_err(|error| error.to_string())?;
            Ok(Some(text))
        }
        Err(FilesHomeError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

pub(super) fn write_restart_policy(directory: &HeldFolder, enabled: bool) -> Result<(), String> {
    let template = read_private(directory, OsStr::new(TEMPLATE))?
        .ok_or("the managed Compose template is missing")?;
    let manifest = restart_policy(template, Profile::ALL.len(), enabled)?;
    directory
        .replace_file(OsStr::new("docker-compose.yml"), manifest.as_bytes())
        .map_err(|error| error.to_string())
}

fn reconcile_text(
    template: String,
    deployed: Option<String>,
    write: impl FnOnce(&str) -> Result<(), String>,
) -> Result<Reconciliation, String> {
    let current = keep_disabled_restart(template, deployed.as_deref())?;
    if deployed.as_ref() == Some(&current) {
        return Ok(Reconciliation {
            had_deployed_manifest: true,
            ..Reconciliation::default()
        });
    }
    write(&current)?;
    Ok(Reconciliation {
        refreshed: true,
        had_deployed_manifest: deployed.is_some(),
        changed_services: deployed
            .map(|deployed| changed_services(&deployed, &current))
            .unwrap_or_default(),
    })
}

/// Puts the whole text in place at once, so that compose never reads half a manifest.
fn replace(path: &Path, text: &str) -> std::io::Result<()> {
    let directory = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(directory)?;
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    file.write_all(text.as_bytes())?;
    #[cfg(unix)]
    file.as_file()
        .set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o644))?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

/// The service definitions by name; none when the text is not a manifest.
fn services(text: &str) -> Vec<(String, Value)> {
    let Ok(document) = serde_yaml::from_str::<Value>(text) else {
        return Vec::new();
    };
    document
        .get("services")
        .and_then(Value::as_mapping)
        .into_iter()
        .flatten()
        .filter_map(|(name, definition)| Some((name.as_str()?.to_owned(), definition.clone())))
        .collect()
}

fn keep_disabled_restart(template: String, deployed: Option<&str>) -> Result<String, String> {
    let names: BTreeSet<_> = services(&template)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    let managed: Vec<_> = services(deployed.unwrap_or_default())
        .into_iter()
        .filter(|(name, _)| names.contains(name))
        .collect();
    let disabled = !managed.is_empty()
        && managed
            .iter()
            .all(|(_, definition)| definition.get("restart").and_then(Value::as_str) == Some("no"));
    if !disabled {
        return Ok(template);
    }
    restart_policy(template, names.len(), false)
}

fn restart_policy(template: String, expected: usize, enabled: bool) -> Result<String, String> {
    if template.matches(DEFAULT_RESTART).count() != expected {
        return Err(
            "Managed service Compose template must define one default restart policy per service"
                .into(),
        );
    }
    if enabled {
        Ok(template)
    } else {
        Ok(template.replace(DEFAULT_RESTART, "restart: \"no\""))
    }
}

fn changed_services(previous: &str, current: &str) -> BTreeSet<String> {
    let previous = services(previous);
    let current = services(current);
    let missing = |from: &[(String, Value)], other: &[(String, Value)]| {
        from.iter()
            .filter(|service| !other.contains(service))
            .map(|(name, _)| name.clone())
            .collect::<BTreeSet<_>>()
    };
    &missing(&previous, &current) | &missing(&current, &previous)
}

/// Refuses a manifest in which a managed profile starts nothing.
pub fn validate_profiles(manifest: &Path) -> Result<(), String> {
    let text = fs::read_to_string(manifest)
        .map_err(|error| format!("Compose file is invalid: {error}"))?;
    let document: Value =
        serde_yaml::from_str(&text).map_err(|error| format!("Compose file is invalid: {error}"))?;
    if document
        .get("services")
        .and_then(Value::as_mapping)
        .is_none()
    {
        return Err("Compose file must define a services mapping".into());
    }
    let services = services(&text);
    let configured: BTreeSet<_> = services
        .iter()
        .filter_map(|(_, definition)| definition.get("profiles")?.as_sequence())
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let missing: Vec<_> = Profile::ALL
        .iter()
        .map(|profile| profile.name())
        .filter(|name| !configured.contains(name))
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "Compose file is missing required profiles: {}",
            missing.join(", ")
        ))
    }
}

/// `docker`'s arguments for one compose action on `profiles`.
pub fn arguments(manifest: &Path, profiles: &[Profile], action: &[&str]) -> Vec<OsString> {
    let mut arguments: Vec<OsString> = vec!["compose".into(), "-f".into(), manifest.into()];
    for profile in profiles {
        arguments.push("--profile".into());
        arguments.push(profile.name().into());
    }
    arguments.extend(action.iter().map(OsString::from));
    arguments
}

/// See [`super::Services::refusal`].
pub(super) async fn refusal(
    environment: &ProviderEnvironment,
    home: &Path,
    limit: Duration,
) -> Option<String> {
    check_docker(environment, home, limit, true).await
}

pub(super) async fn install_refusal(
    environment: &ProviderEnvironment,
    home: &Path,
    limit: Duration,
) -> Option<String> {
    check_docker(environment, home, limit, false).await
}

async fn check_docker(
    environment: &ProviderEnvironment,
    home: &Path,
    limit: Duration,
    require_healthy: bool,
) -> Option<String> {
    let failed = |class: &str| {
        Some(format!(
            "the docker service health check could not run: {class}"
        ))
    };
    let Some(docker) = Docker::find(environment) else {
        return failed("FileNotFoundError");
    };
    // Compose finds its containers by project name, so this does too. The installed directory is
    // always named "services", and a one-off container is not a service.
    let args = [
        "ps",
        "-a",
        "--filter",
        "label=com.docker.compose.project=services",
        "--filter",
        "label=com.docker.compose.oneoff=False",
        "--format",
        "{{.Label \"com.docker.compose.service\"}}\t{{.State}}\t{{.Status}}",
    ];
    let result = docker
        .run(Invocation {
            context: "managed service health check",
            args: args.map(OsString::from).to_vec(),
            directory: home,
            environment,
            overlay: ProviderEnvironment::new(),
            limit,
            cancel: &CancelSignal::new(),
        })
        .await;
    let output = match result {
        Ok(output) if output.code == 0 => output,
        Ok(output) => {
            return Some(format!(
                "the docker service health check failed: exit status {}",
                output.code
            ));
        }
        Err(DockerError::Protected(text)) => return Some(text),
        Err(DockerError::TimedOut) => {
            return Some(format!(
                "the docker service health check timed out after {} seconds",
                limit.as_secs_f64()
            ));
        }
        Err(DockerError::Failed(ChildError::ExecutableNotFound)) => {
            return failed("FileNotFoundError");
        }
        Err(DockerError::Failed(_) | DockerError::Interrupted) => return failed("OSError"),
    };
    // A lost row could be the unhealthy or the duplicate one.
    if output.stdout_cut {
        return Some("the docker service health check gave too much output".into());
    }
    match String::from_utf8(output.stdout) {
        Ok(text) => unhealthy(&text, require_healthy),
        Err(_) => failed("UnicodeDecodeError"),
    }
}

fn unhealthy(listing: &str, require_healthy: bool) -> Option<String> {
    let mut containers: [Option<(&str, &str)>; Profile::ALL.len()] = Default::default();
    for line in listing.lines() {
        let fields: Vec<_> = line.split('\t').collect();
        let [service, state, status] = fields[..] else {
            return Some("the docker service health check gave an unreadable line".into());
        };
        // Each managed service has the name of its profile.
        let Some(index) = Profile::ALL.iter().position(|one| one.name() == service) else {
            continue;
        };
        if containers[index].replace((state, status)).is_some() {
            return Some(format!(
                "docker lists more than one {service} service container"
            ));
        }
    }
    if !require_healthy {
        return None;
    }
    let failing: Vec<_> = Profile::ALL
        .iter()
        .zip(containers)
        .filter_map(|(profile, container)| {
            let detail = match container {
                Some(("running", status)) if status.ends_with("(healthy)") => return None,
                Some((_, status)) => printable(status),
                None => "no container".into(),
            };
            Some(format!("{} ({detail})", profile.name()))
        })
        .collect();
    (!failing.is_empty()).then(|| {
        format!(
            "managed services are not healthy: {}. `gobby restart --docker` restarts them",
            failing.join(", ")
        )
    })
}

/// One bounded line of printable ASCII, safe for a terminal and a log.
pub(super) fn printable(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .take(MAX_DETAIL)
        .collect()
}
