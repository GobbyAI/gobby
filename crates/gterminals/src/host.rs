//! Authenticated, single-owner lifecycle for the persistent gterm host.
#[cfg(unix)]
mod connect;
mod epochs;
#[cfg(unix)]
pub mod launchd;
#[cfg(unix)]
mod process;
use std::collections::BTreeSet;
use std::future::Future;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
#[cfg(unix)]
use std::sync::Mutex;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[cfg(unix)]
use tokio::net::UnixStream;
#[cfg(unix)]
use tokio::process::{Child, Command};
use tokio::sync::watch;
#[cfg(unix)]
use tokio::task::JoinHandle;
#[cfg(unix)]
use tokio::time::timeout;

#[cfg(unix)]
use crate::control::{ControlClient, ControlError};
#[cfg(unix)]
pub(crate) use connect::dial_control;
#[cfg(unix)]
pub use connect::open_control;

mod record;
#[cfg(unix)]
mod recovery;
#[cfg(unix)]
use connect::{adopt_or_spawn, connect, handshake, read_pid, verify_pid};
#[cfg(unix)]
use process::{process_is_host, process_start_fingerprint};
pub use record::HostRecord;

pub const READY_DEADLINE: Duration = Duration::from_millis(2500);
const DEFAULT_WRITE_ACK_TIMEOUT: Duration = Duration::from_secs(6);
/// The pause between tries at a host that is not ready yet.
pub(crate) const CONNECT_RETRY: Duration = Duration::from_millis(25);

#[derive(Debug, Clone)]
pub struct HostOptions {
    pub socket_dir: PathBuf,
    pub binary_path: PathBuf,
    pub machine_id: String,
    pub gobby_home: Option<PathBuf>,
    pub health_interval: Duration,
    pub retry_ceiling: Duration,
    pub shutdown_grace: Duration,
    pub write_ack_timeout: Duration,
    pub spawn_args: Vec<String>,
    /// `Some` starts the host as a launchd job (macOS); `None` is the plain spawn.
    #[cfg(unix)]
    pub launchctl: Option<Arc<dyn launchd::Launchctl>>,
}

impl HostOptions {
    /// Load the installed runtime settings without creating an observer owner.
    pub async fn from_pool(
        pool: &gobby_core::postgres_pool::Pool,
        home: &std::path::Path,
        machine_id: String,
    ) -> anyhow::Result<Option<Self>> {
        let connection = pool.get().await?;
        let rows = connection
            .query(
                "SELECT key, value FROM config_store WHERE key LIKE 'terminal_host.%'",
                &[],
            )
            .await?;
        let mut values = std::collections::BTreeMap::<String, serde_json::Value>::new();
        for row in rows {
            let key: String = row.try_get("key")?;
            let value: String = row.try_get("value")?;
            values.insert(key, serde_json::from_str(&value)?);
        }
        let enabled = values
            .get("terminal_host.enabled")
            .map_or(Some(true), serde_json::Value::as_bool)
            .ok_or_else(|| anyhow::anyhow!("terminal_host.enabled must be a boolean"))?;
        if !enabled {
            return Ok(None);
        }
        let seconds = |key: &str, default: f64, allow_zero: bool| -> anyhow::Result<Duration> {
            let value = values
                .get(key)
                .map_or(Some(default), serde_json::Value::as_f64)
                .ok_or_else(|| anyhow::anyhow!("{key} must be a number"))?;
            anyhow::ensure!(
                value.is_finite() && (value > 0.0 || allow_zero && value == 0.0),
                "invalid {key}"
            );
            Ok(Duration::try_from_secs_f64(value)?)
        };
        let path = |key: &str, default: PathBuf| -> anyhow::Result<PathBuf> {
            let Some(value) = values.get(key).filter(|value| !value.is_null()) else {
                return Ok(default);
            };
            let value = value
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("{key} must be a path"))?;
            let value = gobby_core::config::resolve_env_pattern(value)?.ok_or_else(|| {
                anyhow::anyhow!("{key} contains an unresolved environment variable")
            })?;
            if value == "~/.gobby" {
                return Ok(home.to_owned());
            }
            if let Some(rest) = value.strip_prefix("~/") {
                let user_home =
                    std::env::var_os("HOME").ok_or_else(|| anyhow::anyhow!("HOME is missing"))?;
                return Ok(PathBuf::from(user_home).join(rest));
            }
            Ok(PathBuf::from(value))
        };
        let mut spawn_args = Vec::new();
        for (key, flag, optional) in [
            (
                "terminal_host.max_attachments_total",
                "--max-attachments-total",
                true,
            ),
            (
                "terminal_host.max_attachments_per_terminal",
                "--max-attachments-per-terminal",
                false,
            ),
        ] {
            let Some(value) = values.get(key) else {
                continue;
            };
            if optional && value.is_null() {
                continue;
            }
            let value = value
                .as_u64()
                .ok_or_else(|| anyhow::anyhow!("{key} must be a nonnegative integer"))?;
            spawn_args.extend([flag.to_owned(), value.to_string()]);
        }
        let write_ack_timeout = values
            .get("terminal_host.write_ack_timeout_seconds")
            .map_or(Ok(DEFAULT_WRITE_ACK_TIMEOUT), |value| {
                let seconds = value
                    .as_f64()
                    .filter(|seconds| *seconds > 0.0 && *seconds <= 30.0)
                    .ok_or_else(|| {
                        anyhow::anyhow!("invalid terminal_host.write_ack_timeout_seconds")
                    })?;
                Ok::<_, anyhow::Error>(
                    Duration::try_from_secs_f64(seconds)?.max(Duration::from_nanos(1)),
                )
            })?;
        Ok(Some(Self {
            socket_dir: path("terminal_host.socket_dir", home.to_owned())?,
            binary_path: path("terminal_host.binary_path", home.join("bin/gterm"))?,
            machine_id,
            gobby_home: Some(home.to_owned()),
            health_interval: seconds("terminal_host.health_interval_seconds", 5.0, false)?,
            retry_ceiling: seconds("terminal_host.restart_backoff_ceiling_seconds", 30.0, false)?,
            shutdown_grace: seconds("terminal_host.shutdown_grace_seconds", 10.0, true)?,
            write_ack_timeout,
            spawn_args,
            #[cfg(unix)]
            launchctl: launchd::launchctl_from_config(values.get("terminal_host.launchd_job"))?,
        }))
    }
}

impl Default for HostOptions {
    fn default() -> Self {
        Self {
            socket_dir: PathBuf::from(".gobby"),
            binary_path: PathBuf::from(".gobby/bin/gterm"),
            machine_id: String::new(),
            gobby_home: None,
            health_interval: Duration::from_secs(5),
            retry_ceiling: Duration::from_secs(30),
            shutdown_grace: Duration::from_secs(10),
            write_ack_timeout: DEFAULT_WRITE_ACK_TIMEOUT,
            spawn_args: Vec::new(),
            #[cfg(unix)]
            launchctl: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpochBinding {
    pub machine_id: String,
    pub project_id: String,
    pub host_epoch: String,
    pub state: String,
}

pub trait EpochAuthority: Send + Sync {
    fn bindings<'a>(
        &'a self,
        epoch: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<EpochBinding>, HostFailure>> + Send + 'a>>;

    fn observe_epoch<'a>(
        &'a self,
        _machine: uuid::Uuid,
        _epoch: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), HostFailure>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }

    fn observe_exit<'a>(
        &'a self,
        _machine: uuid::Uuid,
        _epoch: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), HostFailure>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }

    fn epoch_snapshot(
        &self,
        machine: uuid::Uuid,
    ) -> Pin<Box<dyn Future<Output = Result<EpochSnapshot, HostFailure>> + Send + '_>> {
        Box::pin(async move {
            Ok(EpochSnapshot {
                machine_id: machine,
                current_epoch: None,
                exited_epochs: BTreeSet::new(),
            })
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
/// A coherent durable view. Consumers must verify the current host is still live
/// and matches `current_epoch` before reconciling; a snapshot grants no authority
/// to settle an epoch that has not been observed exiting.
pub struct EpochSnapshot {
    pub machine_id: uuid::Uuid,
    pub current_epoch: Option<String>,
    pub exited_epochs: BTreeSet<String>,
}

pub struct PostgresEpochAuthority {
    pool: Arc<gobby_core::postgres_pool::Pool>,
}

impl PostgresEpochAuthority {
    pub fn new(pool: impl Into<Arc<gobby_core::postgres_pool::Pool>>) -> Self {
        Self { pool: pool.into() }
    }
}

impl EpochAuthority for PostgresEpochAuthority {
    fn observe_epoch<'a>(
        &'a self,
        machine: uuid::Uuid,
        epoch: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), HostFailure>> + Send + 'a>> {
        Box::pin(epochs::observe(&self.pool, machine, epoch, false))
    }

    fn observe_exit<'a>(
        &'a self,
        machine: uuid::Uuid,
        epoch: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), HostFailure>> + Send + 'a>> {
        Box::pin(epochs::observe(&self.pool, machine, epoch, true))
    }

    fn epoch_snapshot(
        &self,
        machine: uuid::Uuid,
    ) -> Pin<Box<dyn Future<Output = Result<EpochSnapshot, HostFailure>> + Send + '_>> {
        Box::pin(epochs::snapshot(&self.pool, machine))
    }

    fn bindings<'a>(
        &'a self,
        epoch: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<EpochBinding>, HostFailure>> + Send + 'a>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(authority_failure)?;
            let rows = client
                .query(
                    "SELECT machine_id::text, project_id::text, host_epoch, state
                     FROM terminals WHERE backend = 'native' AND host_epoch = $1",
                    &[&epoch],
                )
                .await
                .map_err(authority_failure)?;
            rows.into_iter()
                .map(|row| {
                    Ok(EpochBinding {
                        machine_id: row.try_get(0).map_err(authority_failure)?,
                        project_id: row.try_get(1).map_err(authority_failure)?,
                        host_epoch: row.try_get(2).map_err(authority_failure)?,
                        state: row.try_get(3).map_err(authority_failure)?,
                    })
                })
                .collect()
        })
    }
}

fn authority_failure(error: impl std::fmt::Display) -> HostFailure {
    HostFailure::Authority(error.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostInfo {
    pub pid: u32,
    pub epoch: String,
    pub version: String,
    pub adopted: bool,
    /// Start fingerprint of `pid` when observed; a reused PID reports a different one.
    pub start_fingerprint: Option<u64>,
}

/// The live start fingerprint of `pid`, as [`HostInfo::start_fingerprint`] records it. `None`
/// when no such process exists or its start cannot be read, which proves nothing.
#[cfg(unix)]
pub fn host_start_fingerprint(pid: u32) -> Option<u64> {
    process_start_fingerprint(pid).ok().flatten()
}

/// No process start identity is available through the unsupported host transport.
#[cfg(not(unix))]
pub fn host_start_fingerprint(_pid: u32) -> Option<u64> {
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostStatus {
    Starting,
    Ready(HostInfo),
    Unavailable(HostFailure),
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HostFailure {
    #[error("epoch_refused")]
    EpochRefused,
    #[error("token_mismatch")]
    TokenMismatch,
    #[error("pid_mismatch")]
    PidMismatch,
    #[error("protocol_mismatch")]
    ProtocolMismatch,
    #[error("authentication_failure")]
    Authentication,
    #[error("pre_adoption_io: {0}")]
    PreAdoptionIo(String),
    #[error("post_adoption_io: {0}")]
    PostAdoptionIo(String),
    #[error("gterm_missing")]
    GtermMissing,
    #[error("host_start_timeout")]
    HostStartTimeout,
    #[error("epoch_authority: {0}")]
    Authority(String),
    #[error("host_manager_stopped")]
    Stopped,
    #[error("unsupported_platform")]
    UnsupportedPlatform,
}

struct Inner {
    options: HostOptions,
    authority: Arc<dyn EpochAuthority>,
    status: watch::Sender<HostStatus>,
    #[cfg(unix)]
    stopped: AtomicBool,
    #[cfg(unix)]
    retry_armed: AtomicBool,
    #[cfg(unix)]
    task: Mutex<Option<JoinHandle<()>>>,
    #[cfg(unix)]
    last_host: Mutex<Option<HostInfo>>,
    record: Mutex<HostRecord>,
}

pub struct HostSupervisor {
    inner: Arc<Inner>,
}

impl HostSupervisor {
    pub fn new(options: HostOptions, authority: Arc<dyn EpochAuthority>) -> Self {
        #[cfg(unix)]
        let initial_status = HostStatus::Starting;
        #[cfg(not(unix))]
        let initial_status = HostStatus::Unavailable(HostFailure::UnsupportedPlatform);
        let (status, _) = watch::channel(initial_status);
        Self {
            inner: Arc::new(Inner {
                options,
                authority,
                status,
                #[cfg(unix)]
                stopped: AtomicBool::new(false),
                #[cfg(unix)]
                retry_armed: AtomicBool::new(false),
                #[cfg(unix)]
                task: Mutex::new(None),
                #[cfg(unix)]
                last_host: Mutex::new(None),
                record: Mutex::default(),
            }),
        }
    }

    #[cfg(unix)]
    pub async fn start(&self) -> Result<HostInfo, HostFailure> {
        let mut status = self.subscribe();
        {
            let mut task = self
                .inner
                .task
                .lock()
                .expect("lifecycle task lock poisoned");
            if self.inner.stopped.load(Ordering::Acquire) {
                return Err(HostFailure::Stopped);
            }
            if let Err(error) = check_socket_paths(&self.inner.options.socket_dir) {
                self.inner
                    .status
                    .send_replace(HostStatus::Unavailable(error.clone()));
                return Err(error);
            }
            if task.is_none() {
                self.inner.retry_armed.store(true, Ordering::Release);
                *task = Some(tokio::spawn(supervise(self.inner.clone())));
            }
        }
        timeout(READY_DEADLINE, async {
            loop {
                match status.borrow_and_update().clone() {
                    HostStatus::Ready(info) => return Ok(info),
                    HostStatus::Unavailable(error) => return Err(error),
                    HostStatus::Stopped => return Err(HostFailure::Stopped),
                    HostStatus::Starting => {}
                }
                status.changed().await.map_err(|_| HostFailure::Stopped)?;
            }
        })
        .await
        .unwrap_or(Err(HostFailure::HostStartTimeout))
    }

    #[cfg(unix)]
    pub fn retry_armed(&self) -> bool {
        self.inner.retry_armed.load(Ordering::Acquire)
    }

    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<HostStatus> {
        self.inner.status.subscribe()
    }

    pub async fn epoch_snapshot(&self) -> Result<EpochSnapshot, HostFailure> {
        let machine =
            uuid::Uuid::parse_str(&self.inner.options.machine_id).map_err(authority_failure)?;
        self.inner.authority.epoch_snapshot(machine).await
    }

    #[cfg(unix)]
    pub async fn stop(&self) {
        let task = {
            let mut task = self
                .inner
                .task
                .lock()
                .expect("lifecycle task lock poisoned");
            self.inner.stopped.store(true, Ordering::Release);
            self.inner.retry_armed.store(false, Ordering::Release);
            self.inner.status.send_replace(HostStatus::Stopped);
            task.take()
        };
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
        // Dropping the control client and Child never kills the persistent host.
    }

    /// Only the runner's explicit terminal-drain intent calls this boundary.
    #[cfg(unix)]
    pub async fn drain(&self) -> Result<(), HostFailure> {
        // Disarm retries and close the owner before opening the drain connection.
        self.stop().await;
        // Python waits 3 * grace + 5s; reserve one second for daemon teardown.
        let budget = self
            .inner
            .options
            .shutdown_grace
            .saturating_mul(3)
            .saturating_add(Duration::from_secs(4));
        let drained = timeout(budget, async {
            if let Some(pid) = self.drain_host().await? {
                epochs::record_confirmed_exit(&self.inner, pid).await?;
            }
            Ok(())
        })
        .await
        .map_err(|_| HostFailure::PostAdoptionIo("drain deadline exceeded".into()))?;
        if drained.is_ok()
            && let Some(launchctl) = &self.inner.options.launchctl
        {
            // launchd keeps a finished job's record; a running one is never touched.
            launchd::bootout_after_drain(launchctl.as_ref(), &self.inner.options.socket_dir);
        }
        drained
    }

    #[cfg(unix)]
    async fn drain_host(&self) -> Result<Option<u32>, HostFailure> {
        let handshake = timeout(READY_DEADLINE, async {
            let Some(stream) = connect(&self.inner.options).await? else {
                return Ok(None);
            };
            handshake(&self.inner.options, stream, true, None)
                .await
                .map(Some)
        })
        .await;
        let grace = self.inner.options.shutdown_grace;
        let grace_ms = u64::try_from(grace.as_millis()).unwrap_or(u64::MAX);
        // Explicit drain must work even when the live host cannot be adopted.
        let pid = if let Ok(Ok(Some((Some(mut client), info)))) = handshake {
            *self
                .inner
                .last_host
                .lock()
                .expect("host observation lock poisoned") = Some(info.clone());
            // A lost reply can mean the host exited. Prove the boundary next.
            let _ = timeout(grace + READY_DEADLINE, client.host_shutdown(grace_ms)).await;
            info.pid
        } else {
            match read_pid(&self.inner.options).await {
                Ok(pid) => pid,
                Err(error) => {
                    return if !tokio::fs::try_exists(
                        self.inner.options.socket_dir.join("gterm.pid"),
                    )
                    .await
                    .map_err(pre_io)?
                    {
                        Ok(None)
                    } else {
                        Err(post_adoption_failure(error))
                    };
                }
            }
        };
        let socket_dir = &self.inner.options.socket_dir;
        if await_host_exit(pid, socket_dir, grace).await? {
            return Ok(Some(pid));
        }
        for signal in ["-TERM", "-KILL"] {
            // Never signal a PID whose installed host identity no longer matches.
            let identity = timeout(READY_DEADLINE, verify_pid(&self.inner.options, pid))
                .await
                .map_err(|_| {
                    HostFailure::PostAdoptionIo("drain identity deadline exceeded".into())
                })?;
            if let Err(error) = identity {
                // The host unlinks its identity before its final process grace.
                // Prove exit even if the pidfile vanished during verification.
                return if await_host_exit(pid, socket_dir, READY_DEADLINE).await? {
                    Ok(Some(pid))
                } else {
                    Err(post_adoption_failure(error))
                };
            }
            let result = timeout(
                READY_DEADLINE,
                Command::new("/bin/kill")
                    .args([signal, &pid.to_string()])
                    .output(),
            )
            .await
            .map_err(|_| HostFailure::PostAdoptionIo("drain signal deadline exceeded".into()))?
            .map_err(|error| HostFailure::PostAdoptionIo(error.to_string()))?;
            if !result.status.success()
                && !process_is_host(pid, socket_dir)
                    .await
                    .map_err(post_adoption_failure)?
            {
                return Ok(Some(pid));
            }
            if await_host_exit(pid, socket_dir, grace.max(Duration::from_millis(100))).await? {
                return Ok(Some(pid));
            }
        }
        Err(HostFailure::PostAdoptionIo(format!(
            "gterm host {} still running after explicit drain",
            pid
        )))
    }
}

#[cfg(not(unix))]
impl HostSupervisor {
    pub async fn start(&self) -> Result<HostInfo, HostFailure> {
        Err(HostFailure::UnsupportedPlatform)
    }

    pub fn retry_armed(&self) -> bool {
        false
    }

    pub async fn stop(&self) {}

    pub async fn drain(&self) -> Result<(), HostFailure> {
        Err(HostFailure::UnsupportedPlatform)
    }
}

#[cfg(unix)]
async fn await_host_exit(
    pid: u32,
    socket_dir: &Path,
    grace: Duration,
) -> Result<bool, HostFailure> {
    let deadline = tokio::time::Instant::now() + grace;
    loop {
        let alive = timeout(READY_DEADLINE, process_is_host(pid, socket_dir))
            .await
            .map_err(|_| {
                HostFailure::PostAdoptionIo("host exit identity deadline exceeded".into())
            })?
            .map_err(post_adoption_failure)?;
        if !alive {
            return Ok(true);
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(false);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(unix)]
impl Drop for HostSupervisor {
    fn drop(&mut self) {
        let mut task = self
            .inner
            .task
            .lock()
            .expect("lifecycle task lock poisoned");
        self.inner.stopped.store(true, Ordering::Release);
        self.inner.retry_armed.store(false, Ordering::Release);
        self.inner.status.send_replace(HostStatus::Stopped);
        if let Some(task) = task.take() {
            task.abort();
        }
    }
}

#[cfg(unix)]
async fn supervise(inner: Arc<Inner>) {
    let mut client = None;
    let mut adopted = true;
    let mut child: Option<SpawnedHost> = None;
    let mut known: Option<epochs::ObservedHost> = None;
    let mut backoff = Duration::from_secs(1);
    loop {
        if inner.stopped.load(Ordering::Acquire) {
            return;
        }
        let observed_exit = epochs::observe_process_exit(&inner, &mut known, &mut child).await;
        if observed_exit.is_ok() && known.is_none() {
            client = None;
        }
        let result = if let Err(error) = observed_exit {
            Err(error)
        } else if let Some(active) = client.as_mut() {
            timeout(READY_DEADLINE, health(active, &inner.options, adopted))
                .await
                .unwrap_or_else(|_| {
                    Err(HostFailure::PostAdoptionIo(
                        "health deadline exceeded".into(),
                    ))
                })
        } else {
            timeout(READY_DEADLINE, adopt_or_spawn(&inner, &mut child))
                .await
                .unwrap_or(Err(HostFailure::HostStartTimeout))
        };
        let result = match result {
            Ok((connected, info)) => {
                known = Some(info.clone().into());
                *inner
                    .last_host
                    .lock()
                    .expect("host observation lock poisoned") = Some(info.clone());
                match uuid::Uuid::parse_str(&inner.options.machine_id) {
                    Ok(machine) => {
                        match inner.authority.observe_epoch(machine, &info.epoch).await {
                            Ok(()) => Ok((connected, info)),
                            Err(error) => Err(error),
                        }
                    }
                    Err(error) => Err(authority_failure(error)),
                }
            }
            Err(error) => Err(error),
        };
        let delay = {
            let _task = inner.task.lock().expect("lifecycle task lock poisoned");
            if inner.stopped.load(Ordering::Acquire) {
                return;
            }
            match result {
                Ok((connected, info)) => {
                    adopted = info.adopted;
                    if let Some(connected) = connected {
                        client = Some(connected);
                    }
                    inner.record_ready(&info);
                    inner.status.send_replace(HostStatus::Ready(info));
                    backoff = Duration::from_secs(1);
                    inner.options.health_interval
                }
                Err(error) => {
                    client = None;
                    let semantic_refusal = error == HostFailure::EpochRefused;
                    inner.status.send_replace(HostStatus::Unavailable(error));
                    let delay = if semantic_refusal {
                        inner.options.health_interval
                    } else {
                        backoff.min(inner.options.retry_ceiling)
                    };
                    backoff = backoff.saturating_mul(2).min(inner.options.retry_ceiling);
                    inner.record_backoff(delay);
                    delay
                }
            }
        };
        tokio::time::sleep(delay).await;
    }
}

#[cfg(unix)]
type Adoption = (Option<ControlClient<UnixStream>>, HostInfo);

#[cfg(unix)]
async fn health(
    client: &mut ControlClient<UnixStream>,
    options: &HostOptions,
    adopted: bool,
) -> Result<Adoption, HostFailure> {
    let ping = client
        .ping()
        .await
        .map_err(|error| control_failure(error, true))?;
    verify_pid(options, ping.host_pid)
        .await
        .map_err(post_adoption_failure)?;
    let start_fingerprint =
        process_start_fingerprint(ping.host_pid).map_err(post_adoption_failure)?;
    Ok((
        None,
        HostInfo {
            pid: ping.host_pid,
            epoch: ping.host_epoch,
            version: ping.version,
            adopted,
            start_fingerprint,
        },
    ))
}

#[cfg(unix)]
fn check_socket_paths(socket_dir: &std::path::Path) -> Result<(), HostFailure> {
    // Supported Unix pathname sockets reserve a byte for the terminating NUL.
    let limit = if cfg!(any(target_os = "linux", target_os = "android")) {
        107
    } else {
        103
    };
    for name in ["gterm-control.sock", "gterm-frames.sock"] {
        let path = socket_dir.join(name);
        std::os::unix::net::SocketAddr::from_pathname(&path).map_err(|error| {
            HostFailure::PreAdoptionIo(format!(
                "invalid gterm socket path {} ({} bytes; AF_UNIX sun_path limit {limit} bytes): \
                 {error}; set terminal_host.socket_dir to a shorter directory",
                path.display(),
                path.as_os_str().as_encoded_bytes().len(),
            ))
        })?;
    }
    Ok(())
}

#[cfg(unix)]
async fn spawn(inner: &Inner) -> Result<SpawnedHost, HostFailure> {
    let options = &inner.options;
    if !tokio::fs::try_exists(&options.binary_path)
        .await
        .map_err(pre_io)?
    {
        return Err(HostFailure::GtermMissing);
    }
    tokio::fs::create_dir_all(&options.socket_dir)
        .await
        .map_err(pre_io)?;
    let token_path = options.socket_dir.join("gterm-control.token");
    let mut token = tokio::fs::OpenOptions::new();
    token.write(true).create_new(true).mode(0o600);
    match token.open(token_path).await {
        Ok(mut file) => {
            use tokio::io::AsyncWriteExt;
            let value = format!(
                "{}{}",
                uuid::Uuid::new_v4().simple(),
                uuid::Uuid::new_v4().simple()
            );
            file.write_all(value.as_bytes()).await.map_err(pre_io)?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(pre_io(error)),
    }
    let logs = options.socket_dir.join("logs");
    tokio::fs::create_dir_all(&logs).await.map_err(pre_io)?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(logs.join("gterm.log"))
        .map_err(pre_io)?;
    let stderr = log.try_clone().map_err(pre_io)?;
    let mut command = host_command(options, log, stderr);
    // Serialize the final spawn with shutdown; no guard crosses an await.
    let _task = inner.task.lock().expect("lifecycle task lock poisoned");
    if inner.stopped.load(Ordering::Acquire) {
        return Err(HostFailure::Stopped);
    }
    if let Some(launchctl) = &options.launchctl {
        // launchctl answers locally and is bounded by LAUNCHCTL_TIMEOUT, so it
        // runs under the same guard as the plain spawn.
        if let Some(label) = launchd::spawn_job(options, launchctl.as_ref())? {
            return Ok(SpawnedHost::Job {
                label,
                launchctl: Arc::clone(launchctl),
            });
        }
    }
    command.spawn().map(SpawnedHost::Process).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            HostFailure::GtermMissing
        } else {
            pre_io(error)
        }
    })
}

/// A host this lifecycle started: a plain child, or a launchd job whose
/// parent is launchd. A job's host writes its own pidfile, so it has no pid here.
#[cfg(unix)]
pub(super) enum SpawnedHost {
    Process(Child),
    Job {
        label: String,
        launchctl: Arc<dyn launchd::Launchctl>,
    },
}

/// What exit observation needs from an owned host.
#[cfg(unix)]
pub(super) trait OwnedHost {
    /// The pid the handshake must match, when this process knows it.
    fn pid(&self) -> Option<u32>;
    /// Whether the host is still this lifecycle's to wait on.
    fn is_owned(&self) -> bool;
    fn try_exited(&mut self) -> Result<bool, HostFailure>;
}

#[cfg(unix)]
impl OwnedHost for Child {
    fn pid(&self) -> Option<u32> {
        self.id()
    }

    fn is_owned(&self) -> bool {
        self.id().is_some()
    }

    fn try_exited(&mut self) -> Result<bool, HostFailure> {
        Ok(self.try_wait().map_err(pre_io)?.is_some())
    }
}

#[cfg(unix)]
impl OwnedHost for SpawnedHost {
    fn pid(&self) -> Option<u32> {
        match self {
            Self::Process(child) => child.id(),
            Self::Job { .. } => None,
        }
    }

    fn is_owned(&self) -> bool {
        match self {
            Self::Process(child) => child.is_owned(),
            Self::Job { .. } => true,
        }
    }

    fn try_exited(&mut self) -> Result<bool, HostFailure> {
        match self {
            Self::Process(child) => child.try_exited(),
            // An unreadable launchd record keeps the job counted as running.
            Self::Job { label, launchctl } => Ok(launchd::job_state(launchctl.as_ref(), label)
                .is_ok_and(|state| state.pid.is_none())),
        }
    }
}

#[cfg(unix)]
fn host_command(options: &HostOptions, log: std::fs::File, stderr: std::fs::File) -> Command {
    let argv = launchd::host_argv(options);
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .env_remove("GOBBY_PANE_ID")
        .env_remove("GOBBY_PANE_REF")
        .env(
            "GTERM_LOG_FILE",
            options.socket_dir.join("logs").join("gterm.log"),
        )
        .stdin(std::process::Stdio::null())
        .stdout(log)
        .stderr(stderr)
        .kill_on_drop(false);
    // The persistent host must not receive the daemon terminal's Ctrl-C.
    command.process_group(0);
    if let Some(home) = &options.gobby_home {
        command.env("GOBBY_HOME", home);
    }
    command
}

#[cfg(unix)]
fn pre_io(error: std::io::Error) -> HostFailure {
    HostFailure::PreAdoptionIo(error.to_string())
}

#[cfg(unix)]
fn post_adoption_failure(error: HostFailure) -> HostFailure {
    match error {
        HostFailure::PreAdoptionIo(message) => HostFailure::PostAdoptionIo(message),
        unchanged @ (HostFailure::EpochRefused
        | HostFailure::TokenMismatch
        | HostFailure::PidMismatch
        | HostFailure::ProtocolMismatch
        | HostFailure::Authentication
        | HostFailure::PostAdoptionIo(_)
        | HostFailure::GtermMissing
        | HostFailure::HostStartTimeout
        | HostFailure::Authority(_)
        | HostFailure::Stopped
        | HostFailure::UnsupportedPlatform) => unchanged,
    }
}

#[cfg(unix)]
fn control_failure(error: ControlError, adopted: bool) -> HostFailure {
    match error {
        ControlError::Host { error, .. } if error == "invalid_token" => HostFailure::TokenMismatch,
        ControlError::Host { error, .. } if error == "unauthenticated" => {
            HostFailure::Authentication
        }
        ControlError::Host { error, .. } if error == "unsupported_protocol" => {
            HostFailure::ProtocolMismatch
        }
        ControlError::NotAuthenticated => HostFailure::Authentication,
        ControlError::UnsupportedProtocol { .. } => HostFailure::ProtocolMismatch,
        error if adopted => HostFailure::PostAdoptionIo(error.to_string()),
        error => HostFailure::PreAdoptionIo(error.to_string()),
    }
}

#[cfg(all(test, unix))]
#[path = "host/tests.rs"]
mod tests;
