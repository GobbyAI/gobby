use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
};

use serde::Deserialize;
use serde_json::Value;

#[cfg(unix)]
use {
    super::integrity::{open_regular_binary, path_error, target},
    gobby_core::bootstrap::{DEFAULT_DAEMON_PORT, DEFAULT_WEBSOCKET_PORT, backend_ports},
    postgres::config::Host,
    std::{collections::BTreeSet, fs::File, io::Read, os::unix::fs::MetadataExt},
};

pub const PROFILE_ENV: &str = "GOBBY_HUB_REHEARSAL_PROFILE";

#[cfg(unix)]
const ROLES: [(&str, u16, &str); 3] = [
    ("postgres", 5432, "/var/lib/postgresql"),
    ("qdrant", 6333, "/qdrant/storage"),
    ("falkordb", 6379, "/var/lib/falkordb/data"),
];

/// Values selected by the one-shot before making an admitted rehearsal probe.
pub struct RehearsalOptions<'a> {
    pub path: Option<&'a Path>,
    pub home: &'a Path,
    pub operator_home: &'a Path,
    pub test_protect: bool,
    pub require_running: bool,
    pub database_url: Option<&'a str>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RehearsalService {
    pub name: String,
    pub container_id: String,
    pub port: u16,
    pub volume: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RehearsalProfile {
    pub version: u8,
    pub run_id: String,
    pub owner_uid: u32,
    pub gobby_home: PathBuf,
    pub postgres_system_identifier: String,
    #[serde(default = "loopback_v4")]
    pub postgres_host: String,
    pub qdrant_url: String,
    pub falkordb_url: String,
    pub services: BTreeMap<String, RehearsalService>,
}

fn loopback_v4() -> String {
    "127.0.0.1".into()
}

/// Read-only probes over the caller's guarded Docker, PostgreSQL and PID adapters.
///
/// Before activation, the caller must prove daemon exclusion through the shared
/// native PID record and maintenance lock, including live-daemon refusal and an
/// admitted held claim. A fixture probe establishes profile validation only.
pub trait RehearsalProbe {
    fn inspect(&self, kind: &str, identity: &str) -> io::Result<Value>;
    fn volume_users(&self, volume: &str) -> io::Result<Vec<String>>;
    fn postgres_system_identifier(&self, database_url: &str) -> io::Result<String>;
    fn pid_is_live(&self, pid: u32) -> io::Result<bool>;
    fn holds_maintenance_claim(&self, _lock_path: &Path) -> bool {
        false
    }
}

#[cfg(unix)]
pub fn load_rehearsal_profile(
    options: &RehearsalOptions<'_>,
    probe: &impl RehearsalProbe,
) -> io::Result<Option<RehearsalProfile>> {
    let Some(path) = options.path.filter(|path| !path.as_os_str().is_empty()) else {
        return Ok(None);
    };
    require(
        options.test_protect,
        "rehearsal profiles require GOBBY_TEST_PROTECT=1",
    )?;
    require(
        path.is_absolute(),
        "rehearsal profile path must be absolute",
    )?;
    let uid = rustix::process::getuid().as_raw();
    let file = open_regular_binary(path)?;
    let metadata = file.metadata()?;
    require(
        metadata.uid() == uid && metadata.mode() & 0o7777 == 0o600,
        "rehearsal profile must be owner-private mode0600",
    )?;
    let mut payload = Vec::new();
    file.take(65537).read_to_end(&mut payload)?;
    require(payload.len() <= 65536, "rehearsal profile is too large")?;
    let mut profile: RehearsalProfile = serde_json::from_slice(&payload)
        .map_err(|_| invalid("cannot read a valid owner-private rehearsal profile"))?;
    require(
        profile.version == 1,
        "unsupported rehearsal profile version",
    )?;
    let run = uuid::Uuid::parse_str(&profile.run_id)
        .map_err(|_| invalid("invalid rehearsal run UUID"))?
        .to_string();
    require(
        profile.owner_uid == uid && profile.gobby_home.is_absolute(),
        "rehearsal requires its own owner-private mode0700 GOBBY_HOME",
    )?;
    let home = normalized_existing_directory(&profile.gobby_home)?;
    let caller_home = normalized_existing_directory(options.home)?;
    let profile_parent = normalized_existing_directory(
        path.parent()
            .ok_or_else(|| invalid("rehearsal profile requires a parent directory"))?,
    )?;
    let metadata = File::from(target(&home)?.directory().map_err(path_error)?).metadata()?;
    let operator_default = options.operator_home.join(".gobby");
    let operator_default = operator_default.canonicalize().unwrap_or(operator_default);
    require(
        home == caller_home
            && home == profile_parent
            && home != operator_default
            && metadata.uid() == uid
            && metadata.mode() & 0o7777 == 0o700,
        "rehearsal requires its own owner-private mode0700 GOBBY_HOME",
    )?;
    profile.gobby_home = home;
    profile.run_id = run;
    profile.check_services()?;
    profile.require_daemonless(probe)?;
    let owner_label = profile.owner_uid.to_string();
    for (role, inner_port, mount) in ROLES {
        profile.check_docker(
            role,
            inner_port,
            mount,
            &owner_label,
            options.require_running,
            probe,
        )?;
    }
    if let Some(database_url) = options.database_url {
        profile.check_database_target(database_url, probe)?;
    }
    Ok(Some(profile))
}

#[cfg(not(unix))]
pub fn load_rehearsal_profile(
    options: &RehearsalOptions<'_>,
    _probe: &impl RehearsalProbe,
) -> io::Result<Option<RehearsalProfile>> {
    if options.path.is_none_or(|path| path.as_os_str().is_empty()) {
        Ok(None)
    } else {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "rehearsal profiles require Unix",
        ))
    }
}

#[cfg(unix)]
fn normalized_existing_directory(path: &Path) -> io::Result<PathBuf> {
    target(path)?.directory().map_err(path_error)?;
    path.canonicalize()
}

impl RehearsalProfile {
    #[cfg(unix)]
    fn check_services(&self) -> io::Result<()> {
        require(
            self.services.len() == ROLES.len()
                && ROLES
                    .iter()
                    .all(|(role, _, _)| self.services.contains_key(*role)),
            "rehearsal requires exactly PostgreSQL, Qdrant and FalkorDB",
        )?;
        let (daemon_backend, websocket_backend) =
            backend_ports(DEFAULT_DAEMON_PORT, DEFAULT_WEBSOCKET_PORT).map_err(io::Error::other)?;
        let mut ports = BTreeSet::new();
        let mut containers = BTreeSet::new();
        let mut volumes = BTreeSet::new();
        for service in self.services.values() {
            let port = service.port;
            require(
                port >= 1024
                    && !matches!(port, 5432 | 6333 | 6334 | 6379 | 16379 | 60887..=60900 | 60990..=60999)
                    && port != daemon_backend
                    && port != websocket_backend,
                "rehearsal cannot use a production or shared-service port",
            )?;
            require(
                dedicated_name(&service.name)
                    && dedicated_name(&service.volume)
                    && service.container_id.len() == 64
                    && service
                        .container_id
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
                "rehearsal requires dedicated names and full Docker IDs",
            )?;
            require(
                ports.insert(port)
                    && containers.insert(&service.container_id)
                    && volumes.insert(&service.volume),
                "rehearsal ports, containers and volumes must be distinct",
            )?;
        }
        require(
            is_loopback(&self.postgres_host),
            "rehearsal PostgreSQL host must be loopback",
        )?;
        endpoint_host(&self.qdrant_url, "http", self.services["qdrant"].port)?;
        endpoint_host(&self.falkordb_url, "redis", self.services["falkordb"].port)?;
        Ok(())
    }

    #[cfg(unix)]
    pub fn require_daemonless(&self, probe: &impl RehearsalProbe) -> io::Result<()> {
        let pid_path = self.gobby_home.join("gobby.pid");
        match std::fs::symlink_metadata(&pid_path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
            Ok(_) => {}
        }
        let mut text = String::new();
        open_regular_binary(&pid_path)?
            .take(65)
            .read_to_string(&mut text)?;
        require(text.len() < 65, "malformed rehearsal PID file")?;
        let pid = text
            .trim()
            .parse::<u32>()
            .map_err(|_| invalid("malformed rehearsal PID file"))?;
        require(
            !probe.pid_is_live(pid)?
                || (pid == std::process::id()
                    && probe.holds_maintenance_claim(&self.gobby_home.join("gobby.pid.lock"))),
            "rehearsal requires a daemonless private home",
        )
    }

    #[cfg(unix)]
    fn check_docker(
        &self,
        role: &str,
        inner_port: u16,
        mount: &str,
        owner_label: &str,
        require_running: bool,
        probe: &impl RehearsalProbe,
    ) -> io::Result<()> {
        let service = &self.services[role];
        let record = probe.inspect("container", &service.container_id)?;
        require(
            record["Id"] == service.container_id && record["Name"] == format!("/{}", service.name),
            "rehearsal container identity changed",
        )?;
        self.check_labels(&record["Config"]["Labels"], role, owner_label)?;
        let config = &record["HostConfig"];
        let network = config["NetworkMode"].as_str().unwrap_or_default();
        require(
            network != "host" && !network.starts_with("container:") && config["Privileged"] != true,
            "rehearsal containers require isolated Docker networking",
        )?;
        require(
            !require_running || record["State"]["Running"] == true,
            "rehearsal container is not running",
        )?;
        let expected_host = match role {
            "postgres" => &self.postgres_host,
            "qdrant" => endpoint_host(&self.qdrant_url, "http", service.port)?,
            _ => endpoint_host(&self.falkordb_url, "redis", service.port)?,
        };
        check_binding(config, inner_port, service.port, expected_host)?;
        let mounts = record["Mounts"].as_array().map(Vec::as_slice);
        require(
            matches!(mounts, Some([actual]) if actual["Type"] == "volume"
                && actual["Name"] == service.volume && actual["Destination"] == mount),
            "rehearsal data volume does not match",
        )?;
        let volume = probe.inspect("volume", &service.volume)?;
        require(
            volume["Name"] == service.volume
                && volume["Driver"] == "local"
                && (volume["Options"].is_null()
                    || volume["Options"]
                        .as_object()
                        .is_some_and(|options| options.is_empty())),
            "rehearsal volume identity or options do not match",
        )?;
        self.check_labels(&volume["Labels"], role, owner_label)?;
        let users = probe.volume_users(&service.volume)?;
        require(
            !users.is_empty() && users.iter().all(|user| user == &service.container_id),
            "rehearsal volume is shared with another container",
        )
    }

    #[cfg(unix)]
    fn check_labels(&self, labels: &Value, role: &str, owner_label: &str) -> io::Result<()> {
        require(
            labels["ai.gobby.rehearsal.run_id"] == self.run_id
                && labels["ai.gobby.rehearsal.owner_uid"] == owner_label
                && labels["ai.gobby.rehearsal.service"] == role,
            "rehearsal Docker ownership labels do not match",
        )
    }

    #[cfg(unix)]
    fn check_database_target(
        &self,
        database_url: &str,
        probe: &impl RehearsalProbe,
    ) -> io::Result<()> {
        let config: postgres::Config = database_url
            .parse()
            .map_err(|_| invalid("malformed rehearsal database URL"))?;
        require(
            matches!(config.get_hosts(), [Host::Tcp(host)] if host == &self.postgres_host)
                && config.get_ports() == [self.services["postgres"].port]
                && config.get_user() == Some("gobby_test")
                && config.get_dbname() == Some("gobby_test")
                && config.get_hostaddrs().is_empty()
                && ["PGHOSTADDR", "PGSERVICE"]
                    .iter()
                    .all(|name| std::env::var_os(name).is_none_or(|value| value.is_empty())),
            "rehearsal requires its exact loopback gobby_test database",
        )?;
        let identifier = probe
            .postgres_system_identifier(database_url)
            .map_err(|_| invalid("could not verify rehearsal PostgreSQL identity"))?;
        require(
            identifier == self.postgres_system_identifier,
            "rehearsal PostgreSQL source identity changed",
        )
    }
}

#[cfg(unix)]
fn check_binding(config: &Value, inner: u16, outer: u16, host: &str) -> io::Result<()> {
    let bindings = config["PortBindings"]
        .as_object()
        .ok_or_else(|| invalid("rehearsal Docker port bindings are missing"))?;
    let port = format!("{inner}/tcp");
    let outer = outer.to_string();
    let mut published = bindings
        .iter()
        .filter(|(_, value)| !value.is_null() && !value.as_array().is_some_and(Vec::is_empty));
    require(
        published.next().is_some_and(|(name, value)| {
            name == &port
                && value.as_array().is_some_and(|entries| {
                    entries
                        .iter()
                        .all(|entry| entry["HostIp"] == host && entry["HostPort"] == outer)
                })
        }) && published.next().is_none(),
        "rehearsal Docker endpoint binding does not match",
    )
}

#[cfg(unix)]
fn dedicated_name(name: &str) -> bool {
    name.strip_prefix("gobby-rehearsal-").is_some_and(|suffix| {
        !suffix.is_empty()
            && suffix
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
    })
}

#[cfg(unix)]
fn is_loopback(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "::1")
}

#[cfg(unix)]
fn endpoint_host<'a>(url: &'a str, scheme: &str, port: u16) -> io::Result<&'a str> {
    let endpoint = (|| {
        let (actual_scheme, authority) = url.split_once("://")?;
        if !actual_scheme.eq_ignore_ascii_case(scheme) {
            return None;
        }
        let authority = authority.strip_suffix('/').unwrap_or(authority);
        let (host, number) = authority.rsplit_once(':')?;
        let host = match host {
            "127.0.0.1" => host,
            "[::1]" => "::1",
            _ => return None,
        };
        (!number.is_empty()
            && number.bytes().all(|byte| byte.is_ascii_digit())
            && number.parse::<u16>().ok()? == port)
            .then_some(host)
    })();
    endpoint.ok_or_else(|| invalid("rehearsal datastore endpoint does not match its owned service"))
}

#[cfg(unix)]
fn require(condition: bool, message: &str) -> io::Result<()> {
    if condition {
        Ok(())
    } else {
        Err(invalid(message))
    }
}

#[cfg(unix)]
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
