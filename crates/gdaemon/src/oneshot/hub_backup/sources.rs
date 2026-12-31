//! Managed stores admitted for one cold backup.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::child::CancelSignal;
use gobby_core::postgres_pool::Pool;
use gobby_maintenance::hub_backup::{
    manifest::HubBackupManifest,
    run::{self, RunRequest, VerificationImages},
    volumes::ColdServiceLimits,
};
use gobby_maintenance::postgres_backup::PostgresBackup;
use gobby_maintenance::services::docker_guard::{Docker, Invocation};
use gobby_runtime::{active_credentials::ActiveCredentials, config::ActiveState};
use serde::Deserialize;

const ROLES: [&str; 3] = ["postgres", "qdrant", "falkordb"];
const PRODUCTION_NAMES: [&str; 3] = ["gobby-postgres", "services-qdrant-1", "services-falkordb-1"];
const TEST_NAMES: [&str; 3] = [
    "gobby-postgres-test-1",
    "gobby-qdrant-test-1",
    "gobby-falkordb-test-1",
];
const PRODUCTION_VOLUMES: [&str; 3] = [
    "gobby_postgres_data",
    "gobby_qdrant_data",
    "gobby_falkordb_data",
];
const TEST_VOLUMES: [&str; 3] = [
    "gobby_test_postgres_data",
    "gobby_test_qdrant_data",
    "gobby_test_falkordb_data",
];
const QDRANT_URL: &str = "databases.qdrant.url";
const QDRANT_KEY: &str = "databases.qdrant.api_key";
const INSPECT: &str = concat!(
    r#"{"id":{{json .Id}},"name":{{json .Name}},"image":{{json .Image}},"#,
    r#""running":{{json .State.Running}},"mounts":{{json .Mounts}},"#,
    r#""ports":{{json .NetworkSettings.Ports}}}"#,
);

#[derive(Deserialize)]
struct Container {
    id: String,
    name: String,
    image: String,
    running: bool,
    mounts: Vec<Mount>,
    ports: BTreeMap<String, Option<Vec<PortBinding>>>,
}

impl Container {
    fn matches_managed(&self, name: &str, expected_id: Option<&str>, volume: &str) -> bool {
        self.running
            && self.name.strip_prefix('/') == Some(name)
            && full_id(&self.id)
            && expected_id.is_none_or(|id| id == self.id.as_str())
            && image_id(&self.image)
            && self
                .mounts
                .iter()
                .any(|mount| mount.kind == "volume" && mount.name.as_deref() == Some(volume))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Mount {
    name: Option<String>,
    #[serde(rename = "Type")]
    kind: String,
}

#[derive(Deserialize)]
struct PortBinding {
    #[serde(rename = "HostPort")]
    port: String,
    #[serde(rename = "HostIp")]
    host: String,
}

pub(super) struct Sources {
    rehearsal: bool,
    containers: [Container; 3],
    volumes: [String; 3],
    qdrant_url: String,
    qdrant_key: Option<String>,
    volume_image: String,
}

impl Sources {
    pub(super) async fn admit(
        postgres: &PostgresBackup,
        url: &str,
        pool: &Arc<Pool>,
        active: Option<&ActiveState>,
        cancel: &CancelSignal,
    ) -> Result<Self, String> {
        let (target, profile) = postgres.hub_backup_target(url.to_owned()).await?;
        let (names, expected_ids, volumes, expected_qdrant) = if let Some(profile) = &profile {
            let [Some(pg), Some(qdrant), Some(falkor)] =
                ROLES.map(|role| profile.services.get(role))
            else {
                return Err("the rehearsal profile must name all hub services".into());
            };
            let services = [pg, qdrant, falkor];
            (
                services.map(|service| service.name.as_str()),
                services.map(|service| Some(service.container_id.as_str())),
                services.map(|service| service.volume.clone()),
                Some(profile.qdrant_url.as_str()),
            )
        } else {
            let (names, volumes) = match target.container.as_str() {
                name if name == PRODUCTION_NAMES[0] => (PRODUCTION_NAMES, PRODUCTION_VOLUMES),
                name if name == TEST_NAMES[0] => (TEST_NAMES, TEST_VOLUMES),
                _ => return Err("the bootstrap does not name a managed hub".into()),
            };
            let qdrant = active
                .and_then(|state| state.document.active_values.get(QDRANT_URL))
                .filter(|value| !value.is_null())
                .map(|value| value.as_str().ok_or("invalid Qdrant URL"))
                .transpose()?;
            (names, [None; 3], volumes.map(str::to_owned), qdrant)
        };

        let docker =
            Docker::find(&postgres.environment).ok_or("Docker executable is unavailable")?;
        let mut inspected = Vec::with_capacity(ROLES.len());
        for ((name, expected_id), volume) in names.into_iter().zip(expected_ids).zip(&volumes) {
            let entry = docker_read(
                &docker,
                postgres,
                [
                    "container",
                    "inspect",
                    "--format",
                    INSPECT,
                    expected_id.unwrap_or(name),
                ],
                cancel,
            )
            .await?;
            let container: Container = serde_json::from_slice(&entry)
                .map_err(|_| "a managed hub container could not be inspected")?;
            if !container.matches_managed(name, expected_id, volume) {
                return Err("an inspected container does not match the managed hub".into());
            }
            inspected.push(container);
        }
        let containers: [Container; 3] = inspected
            .try_into()
            .map_err(|_| "the managed hub must have exactly three containers")?;
        let qdrant_url = local_qdrant(&containers[1], expected_qdrant)?;
        let qdrant_key = match (profile.as_ref(), active) {
            (None, Some(active))
                if active
                    .document
                    .active_values
                    .get(QDRANT_KEY)
                    .is_some_and(|value| !value.is_null() && value.as_str() != Some("")) =>
            {
                let credentials = ActiveCredentials::new(Arc::clone(pool), &postgres.home);
                Some(
                    credentials
                        .resolve_captured(active, &[QDRANT_KEY])
                        .await
                        .map_err(|_| "the active Qdrant credential is unavailable")?
                        .remove(QDRANT_KEY)
                        .flatten()
                        .filter(|key| !key.is_empty())
                        .ok_or("the active Qdrant credential is unavailable")?,
                )
            }
            _ => None,
        };
        let volume_image = docker_read(
            &docker,
            postgres,
            ["image", "inspect", "--format", "{{.Id}}", "alpine"],
            cancel,
        )
        .await?;
        let volume_image = std::str::from_utf8(&volume_image)
            .map_err(|_| "the local volume verification image is unavailable")?
            .trim();
        if !image_id(volume_image) {
            return Err("the local volume verification image is unavailable".into());
        }
        Ok(Self {
            rehearsal: profile.is_some(),
            containers,
            volumes,
            qdrant_url,
            qdrant_key,
            volume_image: volume_image.to_owned(),
        })
    }

    pub(super) fn mode(&self) -> &'static str {
        if self.rehearsal {
            "rehearsal"
        } else {
            "managed"
        }
    }

    pub(super) async fn capture(
        &self,
        postgres: &PostgresBackup,
        database_url: &str,
        output: &Path,
        files_home: &Path,
        limits: ColdServiceLimits,
        cancel: &CancelSignal,
    ) -> Result<HubBackupManifest, String> {
        let [pg, qdrant, falkor] = &self.containers;
        run::run(
            postgres,
            RunRequest {
                output,
                files_home,
                database_url,
                postgres_container: &pg.id,
                gobby_version: env!("CARGO_PKG_VERSION"),
                qdrant_url: &self.qdrant_url,
                qdrant_api_key: self.qdrant_key.as_deref(),
                qdrant_options: None,
                falkordb_container: &falkor.id,
                falkordb_save_limit: Duration::from_secs(300),
                volumes: &self.volumes.each_ref().map(String::as_str),
                volume_containers: &[&pg.id, &qdrant.id, &falkor.id],
                volume_service_limits: limits,
                images: VerificationImages {
                    postgres: &pg.image,
                    qdrant: &qdrant.image,
                    falkordb: &falkor.image,
                    volumes: &self.volume_image,
                },
            },
            cancel,
        )
        .await
    }
}

fn full_id(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn image_id(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(full_id)
}

fn local_qdrant(container: &Container, configured: Option<&str>) -> Result<String, String> {
    const REFUSAL: &str = "the Qdrant URL must identify the managed local container";
    let bindings = container
        .ports
        .get("6333/tcp")
        .and_then(Option::as_ref)
        .ok_or(REFUSAL)?;
    let mut local_bindings = bindings.iter().filter_map(PortBinding::loopback);
    if let Some(configured) = configured.filter(|value| !value.is_empty()) {
        let url = reqwest::Url::parse(configured).map_err(|_| REFUSAL)?;
        let host = url.host_str().ok_or(REFUSAL)?;
        let port = url.port_or_known_default().ok_or(REFUSAL)?;
        if !matches!(url.scheme(), "http" | "https")
            || !matches!(host, "localhost" | "127.0.0.1" | "[::1]")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
            || !local_bindings.any(|(bound_host, bound_port)| {
                port == bound_port && (host == bound_host || host == "localhost")
            })
        {
            return Err(REFUSAL.into());
        }
        return Ok(url.to_string());
    }
    let (host, port) = local_bindings.next().ok_or(REFUSAL)?;
    Ok(format!("http://{host}:{port}"))
}

impl PortBinding {
    fn loopback(&self) -> Option<(&'static str, u16)> {
        let host = match self.host.as_str() {
            "127.0.0.1" | "0.0.0.0" => "127.0.0.1",
            "::1" | "::" => "[::1]",
            _ => return None,
        };
        let port = self.port.parse().ok().filter(|port| *port > 0)?;
        Some((host, port))
    }
}

async fn docker_read<const N: usize>(
    docker: &Docker,
    postgres: &PostgresBackup,
    args: [&str; N],
    cancel: &CancelSignal,
) -> Result<Vec<u8>, String> {
    const REFUSAL: &str = "the managed hub Docker assets could not be read";
    let output = docker
        .run(Invocation {
            context: "hub backup preflight",
            args: args.into_iter().map(Into::into).collect(),
            directory: &postgres.home,
            environment: &postgres.environment,
            overlay: Default::default(),
            limit: Duration::from_secs(30),
            cancel,
        })
        .await
        .map_err(|_| REFUSAL)?;
    if output.code != 0 || output.stdout_cut {
        return Err(REFUSAL.into());
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_source_admission() {
        let id = "a".repeat(64);
        let other_id = "b".repeat(64);
        let fixture = || Container {
            id: id.clone(),
            name: "/managed-qdrant".into(),
            image: format!("sha256:{id}"),
            running: true,
            mounts: vec![Mount {
                name: Some("managed_data".into()),
                kind: "volume".into(),
            }],
            ports: BTreeMap::from([(
                "6333/tcp".into(),
                Some(vec![PortBinding {
                    port: "7123".into(),
                    host: "127.0.0.1".into(),
                }]),
            )]),
        };
        for (case, container, name, expected_id, accepted) in [
            ("managed", fixture(), "managed-qdrant", &id, true),
            ("wrong name", fixture(), "other-qdrant", &id, false),
            ("wrong ID", fixture(), "managed-qdrant", &other_id, false),
            (
                "stopped",
                Container {
                    running: false,
                    ..fixture()
                },
                "managed-qdrant",
                &id,
                false,
            ),
            (
                "missing volume",
                Container {
                    mounts: Vec::new(),
                    ..fixture()
                },
                "managed-qdrant",
                &id,
                false,
            ),
        ] {
            assert_eq!(
                container.matches_managed(name, Some(expected_id), "managed_data"),
                accepted,
                "{case}"
            );
        }
        let container = fixture();
        for (configured, expected) in [
            (
                Some("http://127.0.0.1:7123/"),
                Some("http://127.0.0.1:7123/"),
            ),
            (Some("http://127.0.0.1:7124/"), None),
            (Some("http://192.0.2.7:7123/"), None),
            (None, Some("http://127.0.0.1:7123")),
        ] {
            assert_eq!(
                local_qdrant(&container, configured).ok().as_deref(),
                expected,
                "{configured:?}"
            );
        }
    }
}
