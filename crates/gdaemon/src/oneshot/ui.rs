//! `gdaemon ui`: what the `gobby ui` verbs need from the hub and from the daemon's own code.
//!
//! A port of `src/gobby/cli/exposure_config.py` and of the exposure verbs in
//! `src/gobby/cli/ui.py`. Agents may run these verbs, as in Python.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_core::bootstrap::{HubDatabaseBootstrap, read_hub_database_bootstrap_file};
use gobby_core::json::Json;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::tailscale::serve::{
    ExposureRoute, McpMode, RouteStatus, remove_route, replace_route, route_status,
};
use gobby_core::vite_process::Environment;
use gobby_runtime::config_write::{ConfigWrite, ConfigWriteError, commit_in, locked_snapshot};
use gobby_runtime::secrets::SecretStore;
use gobby_runtime::validation::candidate::ConfigPatch;
use serde_json::{Map, Value, json};
use tokio::runtime::Runtime;

use super::Caller;
use super::managed_services::OperatorHub;
use crate::logging;
use crate::mcp::guards::{Exposure, ExposureMode, exposure_port};
use crate::ui_serving::config::{UiExposureMode, UiMode, UiSettings};
use crate::ui_serving::web_dir::{WebDirSearch, package_from_env};

/// `TAILSCALE_FUNNEL_PORTS`.
const FUNNEL_PORTS: [u16; 3] = [443, 8443, 10000];

#[derive(Debug, clap::Args)]
pub struct Options {
    #[command(subcommand)]
    request: Request,
}

#[derive(Debug, clap::Subcommand)]
enum Request {
    /// Print the folder that a running server was started in, as JSON. Needs no hub, so that a
    /// server can be stopped while the hub is down.
    PreviousWebDir,
    #[command(flatten)]
    Hub(Action),
}

/// What needs the hub.
#[derive(Debug, clap::Subcommand)]
enum Action {
    /// Serve the web UI on this node's tailnet, and record the choice.
    Expose {
        #[arg(long, default_value_t = 443, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    /// Remove the recorded web UI route.
    Unexpose {
        /// Record the removal without a change to Tailscale.
        #[arg(long)]
        forget: bool,
    },
    /// Serve only /mcp on this node, and record the choice.
    McpExpose {
        #[arg(long, default_value_t = 443, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
        /// Publish the route on the public internet.
        #[arg(long)]
        funnel: bool,
    },
    /// Remove the recorded /mcp route.
    McpUnexpose {
        /// Record the removal without a change to Tailscale.
        #[arg(long)]
        forget: bool,
    },
    /// Print the web UI settings as JSON.
    Settings,
    /// Print the state of both recorded routes.
    ExposureStatus,
}

pub fn run(options: Options, _caller: Caller) -> i32 {
    let answer = match options.request {
        Request::PreviousWebDir => Ok(json!(find_web_dir(None)).to_string()),
        Request::Hub(action) => perform(action),
    };
    match answer {
        Ok(text) => {
            println!("{text}");
            0
        }
        Err(error) => {
            logging::raw_stderr(&format!("Error: {error}"));
            1
        }
    }
}

/// Does the action and returns what it prints.
fn perform(action: Action) -> Result<String, String> {
    if let Action::McpExpose { port, funnel: true } = action
        && !FUNNEL_PORTS.contains(&port)
    {
        return Err(format!(
            "mcp_exposure.port {port} cannot be published with Funnel; use 443, 8443 or 10000"
        ));
    }
    let home = gobby_core::gobby_home().map_err(|error| error.to_string())?;
    let bootstrap =
        read_hub_database_bootstrap_file(&gobby_core::bootstrap::runtime_bootstrap_path(&home))
            .ok()
            .flatten()
            // The error could quote the file, which holds the hub's password.
            .ok_or("bootstrap.yaml cannot be read")?;
    let hub = Hub::open(home)?;
    let values = hub.values()?;
    let recorded = Recorded::from_values(&values);
    let daemon_port = bootstrap.daemon_port;
    // `PATH` alone decides which `tailscale` runs, as in Python.
    let tailscale = Path::new("tailscale");

    match action {
        Action::Settings => Ok(settings(&hub.home, &bootstrap, &values)),
        Action::ExposureStatus => {
            let line = |label: &str, mode: &str, route: Option<ExposureRoute>| {
                let status = route.map(|route| route_status(tailscale, daemon_port, route));
                describe(label, mode, status)
            };
            let ui = line("Web UI", recorded.ui_mode(), recorded.ui_route());
            let mcp = line("MCP", recorded.mcp_mode(), recorded.mcp_route());
            Ok(format!("{ui}\n{mcp}"))
        }
        Action::Expose { port } => {
            if recorded.mcp.mode == ExposureMode::Funnel && recorded.mcp.port == port {
                return Err(shared_port(port));
            }
            let result = replace_route(
                tailscale,
                daemon_port,
                recorded.ui_route(),
                ExposureRoute::Ui { port },
                || hub.record("ui_exposure", "tailnet", port),
            )
            .map_err(|error| error.to_string())?;
            let url = result.url.unwrap_or_default();
            Ok(format!("Web UI exposed at {url}"))
        }
        Action::McpExpose { port, funnel } => {
            if funnel && recorded.ui == UiExposureMode::Tailnet && recorded.ui_port == port {
                return Err(shared_port(port));
            }
            let (mode, name) = if funnel {
                (McpMode::Funnel, "funnel")
            } else {
                (McpMode::Tailnet, "tailnet")
            };
            let result = replace_route(
                tailscale,
                daemon_port,
                recorded.mcp_route(),
                ExposureRoute::Mcp { mode, port },
                || hub.record("mcp_exposure", name, port),
            )
            .map_err(|error| error.to_string())?;
            let url = result.url.unwrap_or_default();
            Ok(format!(
                "MCP exposed at {url}\n\
                 Restart the daemon ('gobby restart') to admit this node's name on /mcp."
            ))
        }
        Action::Unexpose { forget } => {
            // Python removes the route on the recorded port even when the mode is off.
            let port = recorded.ui_port;
            let persist = || hub.record("ui_exposure", "off", port);
            if forget {
                persist()?;
                return Ok(
                    "UI exposure intent forgotten; Tailscale Serve state was not changed."
                        .to_owned(),
                );
            }
            remove_route(tailscale, daemon_port, ExposureRoute::Ui { port }, persist)
                .map_err(|error| error.to_string())?;
            Ok("Web UI exposure disabled.".to_owned())
        }
        Action::McpUnexpose { forget } => {
            let route = recorded
                .mcp_route()
                .ok_or("No /mcp exposure is recorded; nothing to remove.")?;
            let persist = || hub.record("mcp_exposure", "off", recorded.mcp.port);
            let done = if forget {
                persist()?;
                "MCP exposure intent forgotten; Tailscale Serve state was not changed."
            } else {
                remove_route(tailscale, daemon_port, route, persist)
                    .map_err(|error| error.to_string())?;
                "MCP exposure disabled."
            };
            Ok(format!(
                "{done}\nRestart the daemon ('gobby restart') to drop the /mcp Host allowance."
            ))
        }
    }
}

/// `DaemonConfig._ui_and_funnel_ports_differ`, checked before any change to Tailscale.
fn shared_port(port: u16) -> String {
    format!(
        "ui_exposure.port {port} is the Funnel port for /mcp; the tailnet UI must use a \
         different port"
    )
}

/// The exposure choices that the hub records.
struct Recorded {
    ui: UiExposureMode,
    ui_port: u16,
    mcp: Exposure,
}

impl Recorded {
    fn from_values(values: &Map<String, Value>) -> Self {
        Self {
            ui: UiSettings::from_values(values).exposure,
            ui_port: exposure_port(values, "ui_exposure.port"),
            mcp: Exposure::from_values(values),
        }
    }

    fn ui_mode(&self) -> &'static str {
        match self.ui {
            UiExposureMode::Off => "off",
            UiExposureMode::Tailnet => "tailnet",
        }
    }

    fn mcp_mode(&self) -> &'static str {
        match self.mcp.mode {
            ExposureMode::Off => "off",
            ExposureMode::Tailnet => "tailnet",
            ExposureMode::Funnel => "funnel",
        }
    }

    fn ui_route(&self) -> Option<ExposureRoute> {
        (self.ui == UiExposureMode::Tailnet).then_some(ExposureRoute::Ui { port: self.ui_port })
    }

    fn mcp_route(&self) -> Option<ExposureRoute> {
        let mode = match self.mcp.mode {
            ExposureMode::Off => return None,
            ExposureMode::Tailnet => McpMode::Tailnet,
            ExposureMode::Funnel => McpMode::Funnel,
        };
        Some(ExposureRoute::Mcp {
            mode,
            port: self.mcp.port,
        })
    }
}

/// `_describe_exposure`. A choice that is off has no status.
fn describe(label: &str, mode: &str, status: Option<RouteStatus>) -> String {
    let Some(status) = status else {
        return format!("{label} exposure: off");
    };
    let funnel = match status.funnel {
        None => "unknown",
        Some(true) => "on",
        Some(false) => "off",
    };
    let state = match status.result {
        Ok(url) => url,
        Err(reason) => format!("degraded: {reason}"),
    };
    format!("{label} exposure: {mode} ({state}; Funnel {funnel})")
}

/// The web source folder. Without `configured`, only the working folder and the environment
/// decide.
fn find_web_dir(configured: Option<&str>) -> Option<String> {
    let environment: Environment = std::env::vars_os().collect();
    let found = WebDirSearch {
        configured,
        source_required: true,
        cwd: std::env::current_dir().ok().as_deref(),
        package: package_from_env(&environment).as_deref(),
        environment: &environment,
    }
    .find();
    found.map(|dir| dir.to_string_lossy().into_owned())
}

/// What the client needs to start, restart and build the web UI.
fn settings(home: &Path, bootstrap: &HubDatabaseBootstrap, values: &Map<String, Value>) -> String {
    let ui = UiSettings::from_values(values);
    let configured_logs = values
        .get("logging.dir")
        .and_then(Value::as_str)
        .filter(|dir| !dir.is_empty())
        .map(Path::new);
    let logs = logging::resolve_dir(&|name| std::env::var(name).ok(), configured_logs, home);
    json!({
        "enabled": ui.enabled,
        "mode": match ui.mode {
            UiMode::Auto => "auto",
            UiMode::Production => "production",
            UiMode::Dev => "dev",
        },
        "host": ui.host,
        "port": bootstrap.ui_port,
        "web_dir": find_web_dir(ui.web_dir.as_deref()),
        "previous_web_dir": find_web_dir(None),
        "log_file": logs.join("ui.log").to_string_lossy(),
        "daemon_port": bootstrap.daemon_port,
        "ws_port": bootstrap.websocket_port,
    })
    .to_string()
}

/// The operator's hub for a caller that is not async: a Tailscale change blocks, and records
/// the choice between two of its own steps.
struct Hub {
    // Dropped before the runtime that its connections run on.
    pool: Arc<Pool>,
    runtime: Runtime,
    home: PathBuf,
}

impl Hub {
    fn open(home: PathBuf) -> Result<Self, String> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|error| format!("the ui runtime could not start: {error}"))?;
        let pool = runtime.block_on(async { OperatorHub { home: &home }.pool() })?;
        Ok(Self {
            pool,
            runtime,
            home,
        })
    }

    /// The recorded settings that these verbs read. Keys without a row are absent.
    fn values(&self) -> Result<Map<String, Value>, String> {
        let rows = self
            .runtime
            .block_on(self.pool.transaction(None, async |tx| {
                let rows = tx
                    .query(
                        "SELECT key, value FROM config_store WHERE key = 'logging.dir' \
                         OR split_part(key, '.', 1) IN ('ui', 'ui_exposure', 'mcp_exposure')",
                        &[],
                    )
                    .await?;
                let mut pairs = Vec::<(String, String)>::with_capacity(rows.len());
                for row in &rows {
                    let key = row.try_get(0).map_err(TransactionError::from)?;
                    let value = row.try_get(1).map_err(TransactionError::from)?;
                    pairs.push((key, value));
                }
                Ok(pairs)
            }))
            .map_err(reason)?;
        rows.into_iter()
            .map(|(key, value)| match serde_json::from_str(&value) {
                Ok(value) => Ok((key, value)),
                Err(_) => Err(format!("the hub's {key} setting is not valid JSON")),
            })
            .collect()
    }

    /// `record_exposure`: writes one section. The write validates the whole configuration, so a
    /// pair that the daemon would refuse is refused here too.
    fn record(&self, section: &str, mode: &str, port: u16) -> Result<(), String> {
        let patch = ConfigPatch {
            values: vec![
                (format!("{section}.mode"), Json::from(&Value::from(mode))),
                (format!("{section}.port"), Json::from(&Value::from(port))),
            ],
            unset: Default::default(),
            secrets: Vec::new(),
        };
        let store = SecretStore::new(Arc::clone(&self.pool), self.home.clone());
        self.runtime
            .block_on(self.pool.transaction(None, async |tx| {
                let snapshot = locked_snapshot(tx, &store).await?;
                let write = ConfigWrite {
                    patch: &patch,
                    expected_revision: snapshot.revision,
                    source: "user",
                    allow_internal: false,
                    namespace: None,
                };
                commit_in(tx, &store, &write).await
            }))
            .map(|_| ())
            .map_err(reason)
    }
}

/// The driver's and the validator's own texts can quote an address or a value.
fn reason(error: ConfigWriteError) -> String {
    match error {
        ConfigWriteError::Database(_) => "the hub is unavailable".to_owned(),
        ConfigWriteError::Secret(_) => "the hub's secret store is unavailable".to_owned(),
        ConfigWriteError::Invalid { .. } => "the hub refused the new settings".to_owned(),
        other => other.to_string(),
    }
}
