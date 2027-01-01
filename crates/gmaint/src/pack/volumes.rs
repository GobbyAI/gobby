//! The Docker volumes of the FalkorDB and Qdrant services in a portable archive.

use std::ffi::OsString;
use std::fs::Permissions;
use std::io::{self, Read as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gobby_core::child::{CancelSignal, ProviderEnvironment};
use serde_yaml::Value;

use super::{UnpackPlan, unpack::METADATA_LIMIT};
use crate::hub_backup::integrity::open_regular_binary;
use crate::hub_backup::inventory::check_volume_archive;
use crate::hub_backup::volumes::{
    BYTES_LIMIT, ColdServiceLimits, ColdWindow, Held, VolumeServices, capture, is_volume_name,
    restore::{RECOVERY, VolumeRestore},
};
use crate::services::docker_guard::{Docker, DockerError, Invocation, Output};

const COMPOSE_FILE: &str = "services/docker-compose.yml";
const PROBE_LIMIT: Duration = Duration::from_secs(5);
const CONTROL_LIMIT: Duration = Duration::from_secs(15);
const PULL_LIMIT: Duration = Duration::from_secs(300);
/// The same mutable tag as in Python. Every container then runs from the resolved image ID.
const IMAGE: &str = "alpine";
const SERVICE_LABELS: &str = r#"{{index .Config.Labels "com.docker.compose.project"}}/{{index .Config.Labels "com.docker.compose.service"}}"#;

/// A service whose volume travels in the archive.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VolumeRole {
    Falkordb,
    Qdrant,
}

impl VolumeRole {
    pub const ALL: [Self; 2] = [Self::Falkordb, Self::Qdrant];

    fn service(self) -> &'static str {
        match self {
            Self::Falkordb => "falkordb",
            Self::Qdrant => "qdrant",
        }
    }

    /// Where the service mounts its volume.
    fn target(self) -> &'static str {
        match self {
            Self::Falkordb => "/var/lib/falkordb/data",
            Self::Qdrant => "/qdrant/storage",
        }
    }

    /// The name in every archive, and the volume of an unchanged installation.
    pub fn archived_name(self) -> &'static str {
        match self {
            Self::Falkordb => "gobby_falkordb_data",
            Self::Qdrant => "gobby_qdrant_data",
        }
    }

    pub(super) fn file_name(self) -> String {
        format!("{}.tar.gz", self.archived_name())
    }

    /// The archive member.
    pub fn member(self) -> String {
        format!("gobby/docker-volumes/{}", self.file_name())
    }
}

/// The volumes that the installation's Compose file gives to the two services.
#[derive(Debug)]
pub struct VolumeNames {
    names: [String; 2],
    /// The services whose name only an archive gave. An existing volume of that name belongs to
    /// somebody else.
    foreign: Vec<VolumeRole>,
}

impl VolumeNames {
    /// Reads the installed Compose file. Without one, the defaults apply.
    pub fn installed(home: &Path) -> Result<Self, String> {
        let defaults = || VolumeRole::ALL.map(|role| role.archived_name().to_owned());
        let mut text = Vec::new();
        // A preview has no claim, so its home can still lead through a link.
        let read = home
            .canonicalize()
            .and_then(|home| open_regular_binary(&home.join(COMPOSE_FILE)))
            .and_then(|file| file.take(METADATA_LIMIT + 1).read_to_end(&mut text));
        match read {
            Ok(size) if size as u64 > METADATA_LIMIT => Err(format!("{COMPOSE_FILE} is too large")),
            Ok(_) => Self::from_compose(&text),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self {
                names: defaults(),
                foreign: Vec::new(),
            }),
            Err(error) => Err(format!("Could not read {COMPOSE_FILE}: {error}")),
        }
    }

    /// The names after an unpack: an archived Compose file replaces the installed one.
    pub fn restored(home: &Path, plan: &UnpackPlan) -> Result<Self, String> {
        let mut restored = match plan.metadata_bytes(COMPOSE_FILE) {
            Ok(Some(text)) => Self::from_compose(&text)?,
            Ok(None) => return Self::installed(home),
            Err(error) => {
                return Err(format!("Could not read the archived Compose file: {error}"));
            }
        };
        let installed = Self::installed(home).ok();
        let foreign = VolumeRole::ALL.into_iter().filter(|role| {
            let name = restored.get(*role);
            let own = installed.as_ref().map(|installed| installed.get(*role));
            name != role.archived_name() && Some(name) != own
        });
        restored.foreign = foreign.collect();
        Ok(restored)
    }

    /// Whether an archive brought a name that this installation does not use.
    pub fn has_foreign(&self) -> bool {
        !self.foreign.is_empty()
    }

    pub fn get(&self, role: VolumeRole) -> &str {
        let [falkordb, qdrant] = &self.names;
        match role {
            VolumeRole::Falkordb => falkordb,
            VolumeRole::Qdrant => qdrant,
        }
    }

    fn from_compose(text: &[u8]) -> Result<Self, String> {
        let compose: Value = serde_yaml::from_slice(text)
            .map_err(|_| format!("{COMPOSE_FILE} is not valid YAML"))?;
        let [falkordb, qdrant] = VolumeRole::ALL.map(|role| {
            named_volume(&compose, role).map_err(|reason| {
                format!(
                    "The Docker volume of the service {} cannot be used: {reason}. \
                     Correct {COMPOSE_FILE} or pass --no-docker",
                    role.service()
                )
            })
        });
        Ok(Self {
            names: [falkordb?, qdrant?],
            foreign: Vec::new(),
        })
    }
}

/// The volume that belongs to one service alone, by its real name.
fn named_volume(compose: &Value, role: VolumeRole) -> Result<String, String> {
    let service = |name: &Value| name.as_str() == Some(role.service());
    let services = compose.get("services").and_then(Value::as_mapping);
    let mounts = |own: bool| {
        services
            .into_iter()
            .flatten()
            .filter(move |(name, _)| service(name) == own)
            .filter_map(|(_, service)| service.get("volumes")?.as_sequence())
            .flatten()
    };
    let sources: Vec<_> = mounts(true)
        .filter_map(|mount| source_at(mount, role.target()))
        .collect();
    let [key] = sources.as_slice() else {
        return Err(format!("it needs one mount at {}", role.target()));
    };
    let volumes = compose.get("volumes").and_then(Value::as_mapping);
    let declared = volumes
        .and_then(|volumes| volumes.get(*key))
        .ok_or("its mount is not a named volume of the file")?;
    let name = |volume: &Value| volume.get("name")?.as_str().map(str::to_owned);
    let own = name(declared)
        .filter(|name| is_volume_name(name))
        .ok_or("the volume has no plain name")?;
    let shared = mounts(false).any(|mount| source(mount) == Some(*key))
        || volumes.into_iter().flatten().any(|(other, volume)| {
            other.as_str() != Some(*key) && name(volume).as_ref() == Some(&own)
        });
    if shared {
        return Err("another service or volume shares it".into());
    }
    Ok(own)
}

/// The source of a mount at `target`, in Compose's short or long form.
fn source_at<'a>(mount: &'a Value, target: &str) -> Option<&'a str> {
    let Some(short) = mount.as_str() else {
        return (mount.get("target")?.as_str()? == target).then(|| source(mount).unwrap_or(""));
    };
    // The source can hold colons of its own when it is a variable with a default.
    let (source, rest) = short.split_once(&format!(":{target}"))?;
    (rest.is_empty() || rest.starts_with(':')).then_some(source)
}

fn source(mount: &Value) -> Option<&str> {
    match mount.as_str() {
        Some(short) => short.split(':').next(),
        None => mount.get("source")?.as_str(),
    }
}

/// What happened to each volume, and to the services that were stopped for it.
#[derive(Debug)]
pub struct VolumeReport<T> {
    pub volumes: Vec<(VolumeRole, Result<T, String>)>,
    pub restart: Result<(), String>,
}

impl<T> VolumeReport<T> {
    fn failed(roles: &[VolumeRole], reason: &str) -> Self {
        Self {
            volumes: roles
                .iter()
                .map(|role| (*role, Err(reason.to_owned())))
                .collect(),
            restart: Ok(()),
        }
    }
}

/// The two volumes through a Docker engine that answered.
pub struct DockerVolumes<'a> {
    docker: Docker,
    environment: &'a ProviderEnvironment,
    home: &'a Path,
    names: &'a VolumeNames,
    cancel: &'a CancelSignal,
    /// Archives on their way into or out of the containers.
    staging: tempfile::TempDir,
}

impl<'a> DockerVolumes<'a> {
    /// Returns nothing when Docker is not available. A refusal by the test protection is an
    /// error, because Docker may well be there.
    pub async fn connect(
        home: &'a Path,
        names: &'a VolumeNames,
        environment: &'a ProviderEnvironment,
        cancel: &'a CancelSignal,
    ) -> Result<Option<Self>, String> {
        let Some(docker) = Docker::find(environment) else {
            return Ok(None);
        };
        let staging = std::env::temp_dir()
            .canonicalize()
            .and_then(|parent| {
                tempfile::Builder::new()
                    .prefix("gobby-pack-volumes-")
                    .permissions(Permissions::from_mode(0o700))
                    .tempdir_in(parent)
            })
            .map_err(|error| format!("Could not create a private folder: {error}"))?;
        let volumes = Self {
            docker,
            environment,
            home,
            names,
            cancel,
            staging,
        };
        match volumes.docker(&["info"], PROBE_LIMIT).await {
            Ok(output) => Ok((output.code == 0).then_some(volumes)),
            Err(DockerError::Protected(reason)) => Err(reason),
            Err(DockerError::Interrupted) => Err("Interrupted while asking Docker".into()),
            Err(DockerError::TimedOut | DockerError::Failed(_)) => Ok(None),
        }
    }

    /// The services whose volume exists.
    pub async fn existing(&self) -> Result<Vec<VolumeRole>, String> {
        let mut roles = Vec::new();
        for role in VolumeRole::ALL {
            let inspect = ["volume", "inspect", self.names.get(role)];
            let output = self.docker(&inspect, CONTROL_LIMIT).await.map_err(reason)?;
            if output.code == 0 {
                roles.push(role);
            }
        }
        Ok(roles)
    }

    /// Refuses to replace a volume that this installation does not use.
    pub async fn refuse_foreign(&self, roles: &[VolumeRole]) -> Result<(), String> {
        let list = ["volume", "ls", "--quiet"];
        let listed = self.docker(&list, CONTROL_LIMIT).await.map_err(reason)?;
        if listed.code != 0 || listed.stdout_cut {
            return Err("the Docker volumes could not be listed".into());
        }
        let existing = text(&listed);
        for role in roles
            .iter()
            .filter(|role| self.names.foreign.contains(role))
        {
            let name = self.names.get(*role);
            if existing.lines().any(|line| line.trim() == name) {
                return Err(format!(
                    "The Docker volume {name} of the archived {COMPOSE_FILE} exists, but this \
                     installation does not use it. Remove the volume or pass --no-docker"
                ));
            }
        }
        Ok(())
    }

    /// Writes one checked archive for each volume while its service is stopped.
    pub async fn export(
        &self,
        roles: &[VolumeRole],
        limits: ColdServiceLimits,
    ) -> VolumeReport<PathBuf> {
        let export = async |role: VolumeRole, image: &str, _: VolumeServices<'_>| {
            let (root, name) = (self.staging.path(), self.names.get(role));
            capture(
                &self.docker,
                self.environment,
                root,
                &[name],
                image,
                self.cancel,
            )
            .await?;
            let exported = root.join(format!("volumes/{name}.tar.gz"));
            // An archive that unpack would refuse is no backup.
            let archive = open_regular_binary(&exported)?;
            check_volume_archive(archive, "The volume", RECOVERY, BYTES_LIMIT)?;
            Ok(exported)
        };
        self.while_stopped(
            roles,
            "Docker volume export",
            limits,
            &Held::default(),
            export,
        )
        .await
    }

    /// Replaces the volumes with the checked content of the archive. A failure leaves the old
    /// content, or keeps the service stopped when that cannot be proved.
    pub async fn import(
        &self,
        plan: &UnpackPlan,
        roles: &[VolumeRole],
        limits: ColdServiceLimits,
    ) -> VolumeReport<()> {
        if self.names.has_foreign()
            && let Err(reason) = self.refuse_foreign(roles).await
        {
            return VolumeReport::failed(roles, &reason);
        }
        for role in roles {
            let path = self.staging.path().join(role.file_name());
            if let Err(error) = plan.stage_docker_volume(*role, &path) {
                return VolumeReport::failed(roles, &error.to_string());
            }
        }
        let held = Held::default();
        let import = async |role: VolumeRole, image: &str, services: VolumeServices<'_>| {
            let restore = VolumeRestore {
                docker: &self.docker,
                environment: self.environment,
                staging: self.staging.path(),
                image,
                cancel: self.cancel,
                held: &held,
            };
            let new = self.names.foreign.contains(&role);
            restore
                .volume(self.names.get(role), new, &role.file_name(), &services)
                .await
        };
        self.while_stopped(roles, "Docker volume import", limits, &held, import)
            .await
    }

    /// One stop of the services for all volumes. A failed volume does not stop the others.
    async fn while_stopped<T>(
        &self,
        roles: &[VolumeRole],
        operation: &str,
        limits: ColdServiceLimits,
        held: &Held,
        each: impl AsyncFn(VolumeRole, &str, VolumeServices<'_>) -> io::Result<T>,
    ) -> VolumeReport<T> {
        let (image, containers) = match self.prepare(roles).await {
            Ok(prepared) => prepared,
            Err(reason) => return VolumeReport::failed(roles, &reason),
        };
        let containers: Vec<Vec<&str>> = containers
            .iter()
            .map(|ids| ids.iter().map(String::as_str).collect())
            .collect();
        let services = |containers| VolumeServices {
            home: self.home,
            containers,
            limits,
        };
        let volumes: Vec<_> = roles.iter().map(|role| self.names.get(*role)).collect();
        let all = containers.concat();
        let window = ColdWindow {
            docker: &self.docker,
            environment: self.environment,
            volumes: &volumes,
            services: services(&all),
            operation,
            cancel: self.cancel,
        };
        let work = async || {
            let mut results = Vec::with_capacity(roles.len());
            for (role, own) in roles.iter().zip(&containers) {
                let result = each(*role, &image, services(own)).await;
                results.push((*role, result.map_err(|error| error.to_string())));
            }
            Ok(results)
        };
        let (results, restart) = window.run(held, work).await;
        VolumeReport {
            volumes: results
                .unwrap_or_else(|error| VolumeReport::failed(roles, &error.to_string()).volumes),
            restart: restart.map_err(|error| error.to_string()),
        }
    }

    /// The image ID, and the containers of each service that mount its volume.
    async fn prepare(&self, roles: &[VolumeRole]) -> Result<(String, Vec<Vec<String>>), String> {
        let image = match self.image().await? {
            Some(image) => image,
            None => {
                let pull = self.docker(&["pull", IMAGE], PULL_LIMIT).await;
                if pull.map_err(reason)?.code != 0 {
                    return Err(format!("the image {IMAGE} could not be pulled"));
                }
                self.image()
                    .await?
                    .ok_or_else(|| format!("the image {IMAGE} is unavailable"))?
            }
        };
        let mut containers = Vec::with_capacity(roles.len());
        for role in roles {
            containers.push(self.containers(*role).await?);
        }
        Ok((image, containers))
    }

    async fn image(&self) -> Result<Option<String>, String> {
        let inspect = ["image", "inspect", "--format", "{{.Id}}", IMAGE];
        let output = self.docker(&inspect, CONTROL_LIMIT).await.map_err(reason)?;
        Ok((output.code == 0).then(|| text(&output)))
    }

    /// Any other container that mounts the volume is left alone, and a running one stops the
    /// whole operation later.
    async fn containers(&self, role: VolumeRole) -> Result<Vec<String>, String> {
        let filter = format!("volume={}", self.names.get(role));
        let list = ["ps", "--all", "--no-trunc", "--quiet", "--filter", &filter];
        let listed = self.docker(&list, CONTROL_LIMIT).await.map_err(reason)?;
        if listed.code != 0 || listed.stdout_cut {
            return Err("the containers of the volume could not be listed".into());
        }
        let expected = format!("services/{}", role.service());
        let mut containers = Vec::new();
        for id in text(&listed).lines() {
            let inspect = ["container", "inspect", "--format", SERVICE_LABELS, id];
            let labels = self.docker(&inspect, CONTROL_LIMIT).await.map_err(reason)?;
            if labels.code != 0 {
                return Err("a container of the volume could not be inspected".into());
            }
            if text(&labels) == expected {
                containers.push(id.to_owned());
            }
        }
        Ok(containers)
    }

    async fn docker(&self, args: &[&str], limit: Duration) -> Result<Output, DockerError> {
        self.docker
            .run(Invocation {
                context: "pack volumes",
                args: args.iter().map(OsString::from).collect(),
                directory: self.home,
                environment: self.environment,
                overlay: ProviderEnvironment::default(),
                limit,
                cancel: self.cancel,
            })
            .await
    }
}

fn text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn reason(error: DockerError) -> String {
    match error {
        DockerError::Protected(reason) => reason,
        DockerError::TimedOut => "a Docker command timed out".into(),
        DockerError::Interrupted => "interrupted".into(),
        DockerError::Failed(_) => "Docker could not be run".into(),
    }
}
