//! Which databases a backup may read and a restore may replace.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gobby_core::child::{CancelSignal, ProviderEnvironment};
use serde_json::Value;
use tokio::runtime::Handle;
use tokio_postgres::Config;
use tokio_postgres::config::Host;

use super::hub::{Failure, connect};
use crate::hub_backup::rehearsal::{
    PROFILE_ENV, RehearsalOptions, RehearsalProbe, RehearsalProfile, load_rehearsal_profile,
};
use crate::services::docker_guard::{Docker, Invocation, is_protected, value};

const PROBE_LIMIT: Duration = Duration::from_secs(30);

/// An allowed database. It has no `Debug`, because the URL holds the password.
pub struct Target {
    pub database_url: String,
    /// The container that runs `pg_dump` and `pg_restore`.
    pub container: String,
}

/// The container behind `database_url`: the managed hub, the protected test database, or the
/// PostgreSQL of a checked rehearsal profile. Every other address is refused.
pub fn container(
    database_url: &str,
    rehearsal: Option<&RehearsalProfile>,
    test_protected: bool,
) -> Result<String, String> {
    if let Some(profile) = rehearsal {
        return Ok(profile.services["postgres"].container_id.clone());
    }
    let config = ["postgres://", "postgresql://"]
        .iter()
        .any(|scheme| database_url.starts_with(scheme))
        .then(|| database_url.parse::<Config>().ok())
        .flatten()
        .unwrap_or_default();
    // The driver tries every host it is given, and an address in the query overrules the name.
    let host = match (config.get_hosts(), config.get_hostaddrs()) {
        // An unescaped `@` in the password would show its end as the host.
        ([Host::Tcp(host)], []) if !host.contains('@') => host.to_ascii_lowercase(),
        _ => String::new(),
    };
    let port = match config.get_ports() {
        [port] => Some(*port),
        _ => None,
    };
    let user = config.get_user().unwrap_or_default();
    let database = config.get_dbname().unwrap_or_default();
    if ["localhost", "127.0.0.1", "::1"].contains(&host.as_str()) {
        match (port, user, database, test_protected) {
            (Some(60891), "gobby", "gobby", false) => return Ok("gobby-postgres".into()),
            (Some(60891), "gobby", "gobby", true) => {
                return Err("The managed production PostgreSQL target is refused while \
                            GOBBY_TEST_PROTECT is on"
                    .into());
            }
            (Some(60892), "gobby_test", "gobby_test", true) => {
                return Ok("gobby-postgres-test-1".into());
            }
            (Some(60892), "gobby_test", "gobby_test", false) => {
                return Err("The managed gobby_test PostgreSQL target requires \
                            GOBBY_TEST_PROTECT=1"
                    .into());
            }
            _ => {}
        }
    }
    let port = port.map(|port| port.to_string());
    let or_missing = |text| Some(text).filter(|text: &&str| !text.is_empty());
    Err(format!(
        "PostgreSQL backup and restore require the Gobby-managed production database or \
         protected gobby_test database; got host={}, port={}, user={}, database={}.",
        or_missing(&host).unwrap_or("<missing>"),
        port.as_deref().unwrap_or("<missing or invalid>"),
        or_missing(user).unwrap_or("<missing>"),
        or_missing(database).unwrap_or("<missing>"),
    ))
}

/// The container of `database_url`, after the checks of a rehearsal profile when the environment
/// names one.
pub(super) async fn resolve(
    home: &Path,
    environment: &ProviderEnvironment,
    database_url: String,
) -> Result<Target, String> {
    resolve_with_profile(home, environment, database_url)
        .await
        .map(|(target, _)| target)
}

pub(super) async fn resolve_with_profile(
    home: &Path,
    environment: &ProviderEnvironment,
    database_url: String,
) -> Result<(Target, Option<RehearsalProfile>), String> {
    let rehearsal = match value(environment, PROFILE_ENV).filter(|path| !path.is_empty()) {
        Some(path) => Some(rehearsal(path.into(), home, environment, &database_url).await?),
        None => None,
    };
    let container = container(&database_url, rehearsal.as_ref(), is_protected(environment))?;
    Ok((
        Target {
            database_url,
            container,
        },
        rehearsal,
    ))
}

async fn rehearsal(
    path: PathBuf,
    home: &Path,
    environment: &ProviderEnvironment,
    database_url: &str,
) -> Result<RehearsalProfile, String> {
    let docker = Docker::find(environment).ok_or("Docker executable is unavailable")?;
    let operator_home =
        gobby_core::activation::account_home().ok_or("the account's home is unknown")?;
    let (home, database_url) = (home.to_owned(), database_url.to_owned());
    let probe = Probe {
        docker,
        home: home.clone(),
        environment: environment.clone(),
        runtime: Handle::current(),
    };
    // The loader and its probes are synchronous.
    tokio::task::spawn_blocking(move || {
        let options = RehearsalOptions {
            path: Some(&path),
            home: &home,
            operator_home: &operator_home,
            test_protect: is_protected(&probe.environment),
            require_running: true,
            database_url: Some(&database_url),
        };
        load_rehearsal_profile(&options, &probe)
    })
    .await
    .map_err(|_| "the rehearsal check stopped unexpectedly")?
    .map_err(|error| error.to_string())?
    .ok_or_else(|| "the rehearsal profile is missing".into())
}

struct Probe {
    docker: Docker,
    home: PathBuf,
    environment: ProviderEnvironment,
    runtime: Handle,
}

impl Probe {
    fn docker(&self, args: &[&str]) -> io::Result<Vec<u8>> {
        let cancel = CancelSignal::new();
        let call = Invocation {
            context: "PostgreSQL rehearsal check",
            args: args.iter().map(Into::into).collect(),
            directory: &self.home,
            environment: &self.environment,
            overlay: ProviderEnvironment::new(),
            limit: PROBE_LIMIT,
            cancel: &cancel,
        };
        match self.runtime.block_on(self.docker.run(call)) {
            Ok(output) if output.code == 0 && !output.stdout_cut => Ok(output.stdout),
            _ => Err(io::Error::other("the rehearsal stack cannot be inspected")),
        }
    }
}

impl RehearsalProbe for Probe {
    fn inspect(&self, kind: &str, identity: &str) -> io::Result<Value> {
        let output = self.docker(&["inspect", "--type", kind, identity])?;
        match serde_json::from_slice::<Vec<Value>>(&output)?.as_mut_slice() {
            [record] => Ok(record.take()),
            _ => Err(io::Error::other("the rehearsal stack is ambiguous")),
        }
    }

    fn volume_users(&self, volume: &str) -> io::Result<Vec<String>> {
        let filter = format!("volume={volume}");
        let listed = self.docker(&[
            "ps",
            "-a",
            "--no-trunc",
            "--filter",
            &filter,
            "--format",
            "{{.ID}}",
        ])?;
        let listed = String::from_utf8(listed).map_err(io::Error::other)?;
        Ok(listed.lines().map(str::to_owned).collect())
    }

    fn postgres_system_identifier(&self, database_url: &str) -> io::Result<String> {
        const UNREADABLE: &str = "the rehearsal database does not name its system";
        let config: Config = database_url
            .parse()
            .map_err(|_| io::Error::other(UNREADABLE))?;
        let identifier: Result<String, Failure> = self.runtime.block_on(async {
            let client = connect(&config, PROBE_LIMIT).await?;
            let row = client
                .query_one(
                    "SELECT system_identifier::text FROM pg_control_system()",
                    &[],
                )
                .await?;
            Ok(row.try_get(0)?)
        });
        identifier.map_err(|_| io::Error::other(UNREADABLE))
    }

    #[cfg(unix)]
    fn pid_is_live(&self, pid: u32) -> io::Result<bool> {
        use rustix::io::Errno;
        use rustix::process::{Pid, test_kill_process};

        let pid = i32::try_from(pid)
            .ok()
            .and_then(Pid::from_raw)
            .ok_or_else(|| io::Error::other("malformed rehearsal PID file"))?;
        match test_kill_process(pid) {
            Ok(()) | Err(Errno::PERM) => Ok(true),
            Err(Errno::SRCH) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    #[cfg(not(unix))]
    fn pid_is_live(&self, _pid: u32) -> io::Result<bool> {
        Err(io::ErrorKind::Unsupported.into())
    }
}
