//! The native UI owns one Vite start per active lease.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use gobby_core::bootstrap::{
    DEFAULT_BIND_HOST, DEFAULT_DAEMON_PORT, DEFAULT_UI_PORT, DEFAULT_WEBSOCKET_PORT,
    read_hub_database_bootstrap_file,
};
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::{Activation, FamilyMode, HookError};
use gobby_core::vite_process::{
    CleanupGate, ProcessTree, SpawnRequest, StartGate, ViteLogOpen, remove_pid_file, spawn,
};
use tokio::sync::watch;

use super::config::{EffectiveUiMode, UiSettings, effective_ui_host};
use super::web_dir::{WebDirSearch, package_from_env};
use super::{Surroundings, string_env};

pub(super) struct ViteLifecycle {
    endpoint: OnceLock<Endpoint>,
    active: Mutex<Option<Running>>,
}

impl ViteLifecycle {
    pub(super) const fn new() -> Self {
        Self {
            endpoint: OnceLock::new(),
            active: Mutex::new(None),
        }
    }

    pub(super) fn start(&self, ctx: &FamilyContext) -> Result<(), HookError> {
        let endpoint = Endpoint::read(ctx.home()).map_err(|error| HookError::Ordinary {
            message: format!("{error:#}"),
        })?;
        let _ = self.endpoint.set(endpoint);
        Ok(())
    }

    pub(super) fn ui_port(&self) -> Option<u16> {
        self.endpoint.get().map(|endpoint| endpoint.ui_port)
    }

    pub(super) fn activate(
        &self,
        activation: &Activation<'_>,
        surroundings: Option<&Surroundings>,
    ) {
        if activation.mode() != FamilyMode::Native {
            return;
        }
        let Some(endpoint) = self.endpoint.get() else {
            return;
        };
        let ctx = activation.ctx();
        let epoch = ctx.config_epoch();
        let settings = UiSettings::from_values(&epoch.active_values);
        if !settings.enabled {
            return;
        }

        let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        if active
            .as_ref()
            .is_some_and(|run| run.finished.has_changed().is_ok())
        {
            return;
        }
        let attempt = Arc::new(Attempt::default());
        let (finished, waiter) = watch::channel(());
        *active = Some(Running {
            attempt: Arc::clone(&attempt),
            finished: waiter,
        });

        let home = ctx.home().to_owned();
        let surroundings = surroundings.cloned().unwrap_or_else(|| Surroundings {
            environment: std::env::vars_os().collect(),
            cwd: std::env::current_dir().ok(),
        });
        let endpoint = endpoint.clone();
        tokio::spawn(async move {
            let _finished = finished;
            let log_dir = epoch
                .active_values
                .get("logging.dir")
                .and_then(|value| value.as_str());
            let log = crate::logging::resolve_dir(
                &|key| string_env(&surroundings.environment, key),
                log_dir.map(Path::new),
                &home,
            )
            .join("ui.log");
            run(attempt, home, settings, surroundings, endpoint, log).await;
        });
    }

    pub(super) async fn deactivate(&self) {
        let mut running = {
            let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(running) = active.take() else {
                return;
            };
            if !running.attempt.stop() {
                return;
            }
            running
        };

        let mut cutoff = Cutoff(Some(&running.attempt));
        // The owner drops the sender after reaping and removing its PID record.
        let _ = running.finished.changed().await;
        cutoff.0 = None;
    }
}

#[derive(Clone)]
struct Endpoint {
    bind_host: String,
    daemon_port: u16,
    ws_port: u16,
    ui_port: u16,
}

impl Endpoint {
    fn read(home: &Path) -> anyhow::Result<Self> {
        let bootstrap = read_hub_database_bootstrap_file(
            &gobby_core::bootstrap::runtime_bootstrap_path(&home),
        )?;
        Ok(match bootstrap {
            Some(bootstrap) => Self {
                bind_host: bootstrap.bind_host,
                daemon_port: bootstrap.daemon_port,
                ws_port: bootstrap.websocket_port,
                ui_port: bootstrap.ui_port,
            },
            None => Self {
                bind_host: DEFAULT_BIND_HOST.to_owned(),
                daemon_port: DEFAULT_DAEMON_PORT,
                ws_port: DEFAULT_WEBSOCKET_PORT,
                ui_port: DEFAULT_UI_PORT,
            },
        })
    }
}

struct Running {
    attempt: Arc<Attempt>,
    finished: watch::Receiver<()>,
}

#[derive(Default)]
struct Attempt(Mutex<Process>);

#[derive(Default)]
struct Process {
    stopping: bool,
    cutoff: bool,
    preparing: bool,
    tree: Option<ProcessTree>,
}

impl Attempt {
    fn stop(&self) -> bool {
        let mut process = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        process.stopping = true;
        kill(process.tree.as_ref());
        process.preparing || process.tree.is_some()
    }
}

impl CleanupGate for Attempt {
    fn run(&self, action: &mut dyn FnMut() -> io::Result<()>) -> io::Result<()> {
        let process = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if process.stopping {
            return Err(io::ErrorKind::Interrupted.into());
        }
        action()
    }
}

struct StartupGate<'a> {
    attempt: &'a Arc<Attempt>,
}

impl StartGate for StartupGate<'_> {
    fn cleanup_gate(&self) -> Option<Arc<dyn CleanupGate>> {
        Some(self.attempt.clone())
    }

    fn prepare_vite(&self) -> ViteLogOpen {
        let mut process = self
            .attempt
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if process.stopping {
            return ViteLogOpen::Stopped;
        }
        process.preparing = true;
        ViteLogOpen::Reserved
    }

    fn admit(&self, step: &mut dyn FnMut() -> Option<ProcessTree>) -> bool {
        let mut process = self
            .attempt
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if process.stopping {
            return false;
        }
        // The PID write also runs through this gate and preserves the current tree.
        if let Some(tree) = step() {
            process.tree = Some(tree);
        }
        true
    }
}

struct Cutoff<'a>(Option<&'a Attempt>);

impl Drop for Cutoff<'_> {
    fn drop(&mut self) {
        if let Some(attempt) = self.0 {
            let mut process = attempt.0.lock().unwrap_or_else(PoisonError::into_inner);
            process.cutoff = true;
            kill(process.tree.as_ref());
        }
    }
}

async fn run(
    attempt: Arc<Attempt>,
    home: PathBuf,
    settings: UiSettings,
    surroundings: Surroundings,
    endpoint: Endpoint,
    log: PathBuf,
) {
    let Ok((surroundings, settings, web_dir, previous_web_dir)) =
        tokio::task::spawn_blocking(move || {
            let package = package_from_env(&surroundings.environment);
            let search = WebDirSearch {
                configured: settings.web_dir.as_deref(),
                source_required: true,
                cwd: surroundings.cwd.as_deref(),
                package: package.as_deref(),
                environment: &surroundings.environment,
            };
            let web_dir = search.find();
            let previous_web_dir = WebDirSearch {
                configured: None,
                ..search
            }
            .find();
            (surroundings, settings, web_dir, previous_web_dir)
        })
        .await
    else {
        return;
    };
    if settings.mode.effective(web_dir.as_deref()) != EffectiveUiMode::Dev {
        return;
    }
    let Some(web_dir) = web_dir else {
        return;
    };

    let request = SpawnRequest {
        host: effective_ui_host(&settings.host, &endpoint.bind_host),
        port: endpoint.ui_port,
        web_dir: &web_dir,
        previous_web_dir: previous_web_dir.as_deref(),
        home: &home,
        log_file: &log,
        daemon_port: endpoint.daemon_port,
        ws_port: endpoint.ws_port,
        environment: &surroundings.environment,
    };
    let mut server = spawn(request, &StartupGate { attempt: &attempt }).await;
    if let Some(server) = &mut server
        && let Err(error) = server.child.wait().await
    {
        tracing::warn!(%error, "Could not wait for the web UI process");
    }
    let tree = attempt
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .tree
        .clone();
    if let Some(tree) = tree {
        kill(Some(&tree));
        while !tree.is_gone() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    let mut process = attempt.0.lock().unwrap_or_else(PoisonError::into_inner);
    process.tree = None;
    process.preparing = false;
    if server.is_some()
        && !process.cutoff
        && let Err(error) = remove_pid_file(&home)
    {
        tracing::warn!(%error, "Could not remove the web UI PID file");
    }
}

fn kill(tree: Option<&ProcessTree>) {
    if let Some(tree) = tree
        && let Err(error) = tree.kill()
    {
        tracing::warn!(%error, "Could not kill the web UI process group");
    }
}
