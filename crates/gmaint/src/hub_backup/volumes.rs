//! Hub data volume capture.

use std::ffi::OsString;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::{fs, io, path::Path, time::Duration};

use gobby_core::child::{CancelSignal, ProviderEnvironment};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::integrity::{file_digest, open_exclusive_binary, open_regular_binary};
use super::inventory::{archive_inventory, tar_stream_inventory};
use super::manifest::ArtifactRecord;
use crate::services::docker_guard::{Docker, DockerError, Invocation, Output};
use crate::services::lock;

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
pub(crate) mod restore;

const ARCHIVE_LIMIT: Duration = Duration::from_secs(3600);
const CONTROL_LIMIT: Duration = Duration::from_secs(15);
#[cfg(unix)]
pub(crate) const BYTES_LIMIT: u64 = 32 * 1024 * 1024 * 1024;
#[cfg(unix)]
const FREE_RESERVE: u64 = 64 * 1024 * 1024;
const BLOCK_BYTES: u64 = 512;
const RUN_LABEL: &str = "ai.gobby.hub-backup";
const INSPECT_LABEL: &str = r#"{{ index .Config.Labels "ai.gobby.hub-backup" }}"#;
const TAR_COMMAND: &str = r#"ulimit -f "$1" || exit 1; shift; exec tar "$@""#;

/// Capture quiesced Docker volumes with an installed image ID.
/// The caller holds service coordination across the source and archive reads.
pub async fn capture(
    docker: &Docker,
    environment: &ProviderEnvironment,
    root: &Path,
    volumes: &[&str],
    image: &str,
    cancel: &CancelSignal,
) -> io::Result<(Vec<ArtifactRecord>, Map<String, Value>)> {
    validate_inputs(volumes, image)?;
    let capture = Capture {
        docker,
        environment,
        root,
        image,
        cancel,
    };
    let mut artifacts = Vec::with_capacity(volumes.len());
    let mut inventories = Map::new();
    for &volume in volumes {
        let (artifact, inventory) = capture.volume(volume).await?;
        artifacts.push(artifact);
        inventories.insert(volume.into(), inventory);
    }
    Ok((
        artifacts,
        Map::from_iter([
            ("volumes".into(), json!(volumes)),
            ("source_inventories".into(), Value::Object(inventories)),
        ]),
    ))
}

fn validate_inputs(volumes: &[&str], image: &str) -> io::Result<()> {
    if !image
        .strip_prefix("sha256:")
        .is_some_and(|id| id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        return Err(invalid("volume capture requires a local Docker image ID"));
    }
    for (index, volume) in volumes.iter().enumerate() {
        if !is_volume_name(volume) || volumes[..index].contains(volume) {
            return Err(invalid("invalid or duplicate Docker volume name"));
        }
    }
    Ok(())
}

pub(crate) fn is_volume_name(name: &str) -> bool {
    name.starts_with(|ch: char| ch.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'_' | b'-' | b'.'))
}

/// Caller-resolved service limits, in whole positive seconds.
#[derive(Clone, Copy, Debug)]
pub struct ColdServiceLimits {
    pub stop_grace_seconds: u32,
    pub restart_health_seconds: u32,
}

/// The caller's admitted, full Docker IDs for the managed hub services.
pub struct VolumeServices<'a> {
    pub home: &'a Path,
    pub containers: &'a [&'a str],
    pub limits: ColdServiceLimits,
}

/// Archives volumes while their services are cold, then restores the prior running set.
pub async fn capture_cold(
    docker: &Docker,
    environment: &ProviderEnvironment,
    root: &Path,
    volumes: &[&str],
    image: &str,
    services: VolumeServices<'_>,
    cancel: &CancelSignal,
) -> io::Result<(Vec<ArtifactRecord>, Map<String, Value>)> {
    validate_inputs(volumes, image)?;
    let window = ColdWindow {
        docker,
        environment,
        volumes,
        services,
        operation: "cold hub volume backup",
        cancel,
    };
    window.check_limits()?;
    if volumes.is_empty() {
        return capture(docker, environment, root, volumes, image, cancel).await;
    }
    if window.services.containers.is_empty() {
        return Err(invalid(
            "cold volume capture requires admitted managed services",
        ));
    }
    let archive = async || capture(docker, environment, root, volumes, image, cancel).await;
    match window.run(&Held::default(), archive).await {
        (result, Ok(())) => result,
        (Ok(_), Err(restart)) => Err(io::Error::other(format!(
            "Service restart failed: {restart}"
        ))),
        (Err(archive), Err(restart)) => Err(io::Error::other(format!(
            "Volume archive failed: {archive}. Service restart also failed: {restart}"
        ))),
    }
}

/// Containers that stay stopped after a cold window, because their volume may be incomplete.
#[derive(Default)]
pub(crate) struct Held(Mutex<Vec<String>>);

impl Held {
    fn ids(&self) -> MutexGuard<'_, Vec<String>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One stop of the services that mount `volumes`.
pub(crate) struct ColdWindow<'a> {
    pub docker: &'a Docker,
    pub environment: &'a ProviderEnvironment,
    pub volumes: &'a [&'a str],
    pub services: VolumeServices<'a>,
    pub operation: &'a str,
    pub cancel: &'a CancelSignal,
}

impl ColdWindow<'_> {
    fn check_limits(&self) -> io::Result<()> {
        let limits = self.services.limits;
        if limits.stop_grace_seconds == 0 || limits.restart_health_seconds == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cold volume service limits must be positive",
            ));
        }
        Ok(())
    }

    /// Runs `work` while no container mounts the volumes, then starts the services that ran
    /// before, except the held ones. Returns the end of the work and of the restart.
    pub(crate) async fn run<T>(
        self,
        held: &Held,
        work: impl AsyncFnOnce() -> io::Result<T>,
    ) -> (io::Result<T>, io::Result<()>) {
        let control = ServiceControl {
            docker: self.docker,
            environment: self.environment,
            home: self.services.home,
            limits: self.services.limits,
        };
        let (containers, cancel) = (self.services.containers, self.cancel);
        let (lock, running) = match self.admit(&control).await {
            Ok(admitted) => admitted,
            Err(error) => return (Err(error), Ok(())),
        };
        let mut restart = RestoreServices {
            control: &control,
            running: &running,
            held,
            lock: Some(lock),
            stop: None,
        };
        let result = async {
            if !running.is_empty() {
                restart.stop().await?;
            }
            for id in containers {
                let state = control.state(id, cancel).await?;
                if state.running {
                    return Err(io::Error::other(format!(
                        "managed container {id} still running after stop"
                    )));
                }
                if state.exit_code == 137 && running.contains(id) {
                    return Err(io::Error::other(format!(
                        "managed container {id} had an unclean stop (exit 137)"
                    )));
                }
            }
            if cancel.is_cancelled() {
                return Err(interrupted());
            }
            for volume in self.volumes {
                control.unmounted(volume, cancel).await?;
            }
            if cancel.is_cancelled() {
                return Err(interrupted());
            }
            work().await
        }
        .await;
        (result, restart.finish().await)
    }

    async fn admit(
        &self,
        control: &ServiceControl<'_>,
    ) -> io::Result<(lock::ServicesLock, Vec<&str>)> {
        self.check_limits()?;
        let containers = self.services.containers;
        for (index, id) in containers.iter().enumerate() {
            if id.len() != 64
                || !id.bytes().all(|byte| byte.is_ascii_hexdigit())
                || containers[..index].contains(id)
            {
                return Err(invalid("invalid or duplicate managed container ID"));
            }
        }
        let lock = lock::acquire(
            self.services.home,
            self.operation,
            CONTROL_LIMIT,
            self.cancel,
        )
        .await
        .map_err(io::Error::other)?;
        let mut running = Vec::new();
        for &id in containers {
            if control.state(id, self.cancel).await?.running {
                running.push(id);
            }
        }
        if self.cancel.is_cancelled() {
            return Err(interrupted());
        }
        Ok((lock, running))
    }
}

struct RestoreServices<'a> {
    control: &'a ServiceControl<'a>,
    running: &'a [&'a str],
    held: &'a Held,
    lock: Option<lock::ServicesLock>,
    stop: Option<tokio::task::JoinHandle<io::Result<()>>>,
}

impl RestoreServices<'_> {
    /// The services to start again.
    fn restarted(&self) -> Vec<String> {
        let held = self.held.ids();
        let running = self.running.iter().map(|id| (*id).to_owned());
        running.filter(|id| !held.contains(id)).collect()
    }

    async fn stop(&mut self) -> io::Result<()> {
        let docker = self.control.docker.clone();
        let environment = self.control.environment.clone();
        let home = self.control.home.to_owned();
        let limits = self.control.limits;
        let ids: Vec<_> = self.running.iter().map(|id| (*id).to_owned()).collect();
        // Retain the running stop through cancellation or abandonment of capture.
        let pending = self.stop.insert(tokio::spawn(async move {
            let control = ServiceControl {
                docker: &docker,
                environment: &environment,
                home: &home,
                limits,
            };
            let ids: Vec<_> = ids.iter().map(String::as_str).collect();
            control.stop(&ids).await
        }));
        let result = pending.await;
        self.stop = None;
        result.map_err(io::Error::other)?
    }

    async fn finish(&mut self) -> io::Result<()> {
        let ids = self.restarted();
        let ids: Vec<_> = ids.iter().map(String::as_str).collect();
        let result = self.control.restart(&ids).await;
        self.lock = None;
        result
    }
}

impl Drop for RestoreServices<'_> {
    fn drop(&mut self) {
        let Some(lock) = self.lock.take() else { return };
        if self.running.is_empty() {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let docker = self.control.docker.clone();
        let environment = self.control.environment.clone();
        let home = self.control.home.to_owned();
        let limits = self.control.limits;
        let ids = self.restarted();
        let stop = self.stop.take();
        // Keep the service lock until the compensating restart finishes.
        drop(runtime.spawn(async move {
            let _lock = lock;
            if let Some(stop) = stop
                && let Err(error) = stop
                    .await
                    .map_err(io::Error::other)
                    .and_then(|result| result)
            {
                eprintln!("Hub backup service stop after abandonment failed: {error}");
            }
            let control = ServiceControl {
                docker: &docker,
                environment: &environment,
                home: &home,
                limits,
            };
            let ids: Vec<_> = ids.iter().map(String::as_str).collect();
            if let Err(error) = control.restart(&ids).await {
                eprintln!("Hub backup service restart after abandonment failed: {error}");
            }
        }));
    }
}

struct ServiceControl<'a> {
    docker: &'a Docker,
    environment: &'a ProviderEnvironment,
    home: &'a Path,
    limits: ColdServiceLimits,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ContainerState {
    running: bool,
    exit_code: i32,
    health: Option<ContainerHealth>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ContainerHealth {
    status: String,
}

impl ServiceControl<'_> {
    async fn run(&self, args: &[&str], cancel: &CancelSignal) -> io::Result<Vec<u8>> {
        self.run_with_limit(args, CONTROL_LIMIT, cancel).await
    }

    async fn run_with_limit(
        &self,
        args: &[&str],
        limit: Duration,
        cancel: &CancelSignal,
    ) -> io::Result<Vec<u8>> {
        let output = self
            .docker
            .run(Invocation {
                context: "hub backup volume service control",
                args: args.iter().map(OsString::from).collect(),
                directory: self.home,
                environment: self.environment,
                overlay: ProviderEnvironment::default(),
                limit,
                cancel,
            })
            .await
            .map_err(docker_error)?;
        if output.code != 0 || output.stdout_cut {
            return Err(io::Error::other(format!(
                "Docker {} returned incomplete or unsuccessful output (exit {})",
                args[0], output.code
            )));
        }
        Ok(output.stdout)
    }

    async fn stop(&self, ids: &[&str]) -> io::Result<()> {
        let grace = self.limits.stop_grace_seconds.to_string();
        let limit = Duration::from_secs(u64::from(self.limits.stop_grace_seconds)) + CONTROL_LIMIT;
        let mut args = vec!["stop", "-t", grace.as_str()];
        args.extend_from_slice(ids);
        let cancel = CancelSignal::new();
        let Err(first) = self.run_with_limit(&args, limit, &cancel).await else {
            return Ok(());
        };
        // A failed client may leave the engine stopping containers. Wait on
        // a second bounded stop before attempting to start them again.
        match self.run_with_limit(&args, limit, &cancel).await {
            Ok(_) => Err(first),
            Err(retry) => Err(io::Error::new(
                first.kind(),
                format!("{first}. Stop retry also failed: {retry}"),
            )),
        }
    }

    async fn unmounted(&self, volume: &str, cancel: &CancelSignal) -> io::Result<()> {
        let filter = format!("volume={volume}");
        let mounts = self
            .run(
                &["ps", "--no-trunc", "--quiet", "--filter", &filter],
                cancel,
            )
            .await?;
        if !mounts.trim_ascii().is_empty() {
            return Err(io::Error::other(
                "a running container still mounts a backup volume",
            ));
        }
        Ok(())
    }

    async fn state(&self, id: &str, cancel: &CancelSignal) -> io::Result<ContainerState> {
        let output = self
            .run(&["inspect", "--format", "{{json .State}}", id], cancel)
            .await?;
        serde_json::from_slice(&output).map_err(|_| invalid("invalid managed container state"))
    }

    async fn action(&self, action: &str, ids: &[&str], cancel: &CancelSignal) -> io::Result<()> {
        let args: Vec<_> = std::iter::once(action).chain(ids.iter().copied()).collect();
        self.run(&args, cancel).await.map(drop)
    }

    async fn restart(&self, ids: &[&str]) -> io::Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let cancel = CancelSignal::new();
        let mut failed = Vec::new();
        for id in ids {
            if let Err(error) = self.action("start", &[*id], &cancel).await {
                failed.push(error.to_string());
            }
        }
        if !failed.is_empty() {
            return Err(io::Error::other(failed.join(". ")));
        }
        let limit = Duration::from_secs(u64::from(self.limits.restart_health_seconds));
        tokio::time::timeout(limit, async {
            loop {
                let mut healthy = true;
                for id in ids {
                    let state = self.state(id, &cancel).await?;
                    healthy &= state.running
                        && state.health.is_none_or(|health| health.status == "healthy");
                }
                if healthy {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "managed containers did not become healthy",
            )
        })?
    }
}

struct Capture<'a> {
    docker: &'a Docker,
    environment: &'a ProviderEnvironment,
    root: &'a Path,
    image: &'a str,
    cancel: &'a CancelSignal,
}

impl Capture<'_> {
    async fn volume(&self, volume: &str) -> io::Result<(ArtifactRecord, Value)> {
        if self.cancel.is_cancelled() {
            return Err(interrupted());
        }
        let args = ["volume", "inspect", "--format", "{{.Name}}", volume]
            .into_iter()
            .map(OsString::from)
            .collect();
        let output = self
            .run(args, CONTROL_LIMIT, self.cancel)
            .await
            .map_err(docker_error)?;
        if output.code != 0 || output.stdout_cut || output.stdout.trim_ascii() != volume.as_bytes()
        {
            return Err(io::Error::other("Docker volume is unavailable for capture"));
        }

        let mut builder = tempfile::Builder::new();
        builder.prefix(".volume-");
        #[cfg(unix)]
        builder.permissions(fs::Permissions::from_mode(0o700));
        let staging = builder.tempdir_in(self.root)?;
        let inventory_path = staging.path().join("inventory.tar");
        open_exclusive_binary(&inventory_path)?;
        let limit = capture_limit(staging.path(), false)?;
        self.tar(volume, staging.path(), "inventory.tar", false, limit)
            .await?;
        let source = tokio::task::spawn_blocking(move || {
            let file = open_regular_binary(&inventory_path)?;
            if file.metadata()?.len() > limit {
                return Err(invalid("volume source inventory exceeded its byte limit"));
            }
            let source = tar_stream_inventory(file, "volume source inventory")?;
            fs::remove_file(inventory_path)?;
            Ok::<_, io::Error>(source)
        })
        .await
        .map_err(io::Error::other)??;

        let archived = staging.path().join("archive.tar.gz");
        open_exclusive_binary(&archived)?;
        let limit = capture_limit(staging.path(), true)?;
        self.tar(volume, staging.path(), "archive.tar.gz", true, limit)
            .await?;
        let relative = format!("volumes/{volume}.tar.gz");
        let name = format!("volume-{volume}");
        let destination = self.root.join(&relative);
        let cancel = self.cancel.clone();
        tokio::task::spawn_blocking(move || {
            let _staging = staging;
            if open_regular_binary(&archived)?.metadata()?.len() > limit {
                return Err(invalid("volume archive exceeded its byte limit"));
            }
            if archive_inventory(&archived, "volume archive inventory")? != source {
                return Err(invalid("volume archive did not match source inventory"));
            }
            let artifact = publish(&archived, &destination, name, relative, &cancel)?;
            Ok((artifact, json!(source)))
        })
        .await
        .map_err(io::Error::other)?
    }

    async fn tar(
        &self,
        volume: &str,
        staging: &Path,
        file: &str,
        compressed: bool,
        limit: u64,
    ) -> io::Result<()> {
        let stage = mount_source(staging)?;
        let name = format!("gobby-hub-backup-{}", uuid::Uuid::new_v4());
        let label = format!("{RUN_LABEL}={name}");
        let source = format!("type=volume,src={volume},dst=/source,readonly,volume-nocopy");
        let output = format!("type=bind,src={stage},dst=/backup");
        let blocks = (limit / BLOCK_BYTES).to_string();
        let path = format!("/backup/{file}");
        let mode = if compressed { "czf" } else { "cf" };
        let args = [
            "run",
            "--rm",
            "--name",
            &name,
            "--label",
            &label,
            "--pull",
            "never",
            "--network",
            "none",
            "--cap-drop",
            "ALL",
            "--cap-add",
            "DAC_READ_SEARCH",
            "--security-opt",
            "no-new-privileges",
            "--read-only",
            "--mount",
            &source,
            "--mount",
            &output,
            "--entrypoint",
            "/bin/sh",
            self.image,
            "-c",
            TAR_COMMAND,
            "volume-capture",
            &blocks,
            mode,
            &path,
            "-C",
            "/source",
            ".",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        let output = self.run_owned(&name, args, self.cancel).await?;
        if output.code == 0 {
            Ok(())
        } else {
            Err(volume_archive_error(&output))
        }
    }

    /// Runs the container `name` to its end, or removes it when the run was cut off.
    async fn run_owned(
        &self,
        name: &str,
        args: Vec<OsString>,
        cancel: &CancelSignal,
    ) -> io::Result<Output> {
        match self.run(args, ARCHIVE_LIMIT, cancel).await {
            Ok(output) if output.code == 0 || !cancel.is_cancelled() => Ok(output),
            Ok(_) | Err(DockerError::Interrupted | DockerError::TimedOut) => {
                let error = if cancel.is_cancelled() {
                    interrupted()
                } else {
                    io::Error::new(io::ErrorKind::TimedOut, "volume capture timed out")
                };
                self.remove_owned_container(name).await.map_err(|cleanup| {
                    io::Error::new(error.kind(), format!("{error}; {cleanup}"))
                })?;
                Err(error)
            }
            Err(error) => Err(docker_error(error)),
        }
    }

    async fn remove_owned_container(&self, name: &str) -> io::Result<()> {
        let cancel = CancelSignal::new();
        if !self.container_exists(name, &cancel).await? {
            return Ok(());
        }
        let rm = ["rm", "-f", name].into_iter().map(OsString::from).collect();
        let remove = self.run(rm, CONTROL_LIMIT, &cancel).await;
        if !self.container_exists(name, &cancel).await? {
            return Ok(());
        }
        let failure = if remove.is_err() {
            "could not remove"
        } else {
            "could not confirm removal of"
        };
        Err(io::Error::other(format!(
            "{failure} volume capture container {name}"
        )))
    }

    async fn container_exists(&self, name: &str, cancel: &CancelSignal) -> io::Result<bool> {
        let inspect = [
            "inspect",
            "--type",
            "container",
            "--format",
            INSPECT_LABEL,
            name,
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        let output = self
            .run(inspect, CONTROL_LIMIT, cancel)
            .await
            .map_err(docker_error)?;
        if output.code == 0 && !output.stdout_cut && output.stdout.trim_ascii() == name.as_bytes() {
            return Ok(true);
        }
        if output.code == 1
            && ["Error: No such object: ", "Error: No such container: "]
                .iter()
                .any(|prefix| output.stderr.trim_ascii() == format!("{prefix}{name}").as_bytes())
        {
            return Ok(false);
        }
        Err(io::Error::other(format!(
            "could not verify ownership or absence of volume capture container {name}"
        )))
    }

    async fn run(
        &self,
        args: Vec<OsString>,
        limit: Duration,
        cancel: &CancelSignal,
    ) -> Result<Output, DockerError> {
        self.docker
            .run(Invocation {
                context: "hub backup volume capture",
                args,
                directory: self.root,
                environment: self.environment,
                overlay: ProviderEnvironment::default(),
                limit,
                cancel,
            })
            .await
    }
}

/// A staging folder as Docker's comma-separated mount option can name it.
fn mount_source(staging: &Path) -> io::Result<&str> {
    staging
        .to_str()
        .filter(|path| path.starts_with('/') && !path.contains([',', '"', '\n', '\r']))
        .ok_or_else(|| invalid("volume capture requires a representable private staging path"))
}

fn volume_archive_error(output: &Output) -> io::Error {
    // Docker captures bounded stderr. Report only known reasons, since tar can print file names.
    let reason = output
        .stderr
        .split(|&byte| byte == b'\n')
        .find_map(|line| {
            let reason = line.rsplit(|&byte| byte == b':').next()?.trim_ascii();
            match reason {
                b"Permission denied" => Some("permission denied"),
                b"No space left on device" => Some("no space left on device"),
                b"No such file or directory" => Some("missing path"),
                _ => None,
            }
        })
        .unwrap_or("other error");
    io::Error::other(format!(
        "Docker volume archive command failed (exit {}: {reason})",
        output.code
    ))
}

fn publish(
    source: &Path,
    destination: &Path,
    name: String,
    path: String,
    cancel: &CancelSignal,
) -> io::Result<ArtifactRecord> {
    if cancel.is_cancelled() {
        return Err(interrupted());
    }
    let mut input = open_regular_binary(source)?;
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut output = open_exclusive_binary(destination)?;
    let result = (|| {
        io::copy(&mut input, &mut output)?;
        output.sync_all()?;
        let (sha256, size_bytes) = file_digest(destination)?;
        if cancel.is_cancelled() {
            return Err(interrupted());
        }
        Ok(ArtifactRecord {
            name,
            path,
            sha256,
            size_bytes,
        })
    })();
    if result.is_err() {
        fs::remove_file(destination)?;
    }
    result
}

#[cfg(unix)]
fn capture_limit(path: &Path, copy: bool) -> io::Result<u64> {
    let stats = rustix::fs::statvfs(path)?;
    let available = stats.f_bavail.saturating_mul(stats.f_frsize);
    let usable = available.saturating_sub(FREE_RESERVE);
    let limit = if copy { usable / 2 } else { usable }.min(BYTES_LIMIT);
    if limit < BLOCK_BYTES {
        return Err(io::Error::other(
            "insufficient free space for private volume capture",
        ));
    }
    Ok(limit)
}

#[cfg(not(unix))]
fn capture_limit(_path: &Path, _copy: bool) -> io::Result<u64> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "volume capture is unavailable on this platform",
    ))
}

fn docker_error(error: DockerError) -> io::Error {
    match error {
        DockerError::Interrupted => interrupted(),
        DockerError::TimedOut => io::Error::new(
            io::ErrorKind::TimedOut,
            "volume capture Docker command timed out",
        ),
        _ => io::Error::other("volume capture Docker command could not run"),
    }
}

fn interrupted() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "volume capture interrupted")
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
