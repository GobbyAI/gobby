//! The `gobby ui` verbs that expose, start, stop and build the web UI: `src/gobby/cli/ui.py`.
//!
//! `gdaemon ui` changes the exposure, reads the settings and finds the web folder.

use std::path::{Path, PathBuf};

use gobby_core::vite_process::{
    running_pid, spawn, stop, Environment, SpawnRequest, StopRequest, SystemProcesses,
};
use serde::{de::DeserializeOwned, Deserialize};
use tracing::instrument::WithSubscriber as _;
use tracing::Subscriber;

use super::npm;
use crate::command::click::{Arguments, Click, ValueOption};
use crate::command::operator::{escape_terminal_multiline, OperatorOutput};
use crate::command::operator_dispatch::OperatorContext;
use crate::command::rollback::python_repr;

const HELP_ONLY: &str = "  --help  Show this message and exit.\n";
const FORGET: &str = "  --forget  Forget Gobby's exposure intent without asserting Serve state was
            removed.
  --help    Show this message and exit.\n";
const NO_WEB_DIR: &str = "Error: web/ source tree with package.json not found. \
                          Run from a repo checkout or set ui.web_dir in config.\n";

/// The help and the options of a verb.
struct Verb {
    about: &'static str,
    options: &'static str,
    switches: &'static [&'static str],
    values: &'static [ValueOption],
}

impl Verb {
    fn named(name: &str) -> Option<Self> {
        let plain = |about| Self {
            about,
            options: HELP_ONLY,
            switches: &[],
            values: &[],
        };
        let forget = |about| Self {
            about,
            options: FORGET,
            switches: &["--forget"],
            values: &[],
        };
        const PORT: &[ValueOption] = &[ValueOption {
            long: "--port",
            short: None,
        }];
        Some(match name {
            "build" => plain("Build the web UI for production."),
            "install-deps" => plain("Install web UI dependencies."),
            "restart" => plain("Restart the web UI server."),
            "start" => plain("Start the web UI server."),
            "status" => plain("Show web UI server status."),
            "stop" => plain("Stop the web UI server."),
            "unexpose" => forget("Remove Gobby's recorded Web UI Tailscale handler."),
            "mcp-unexpose" => forget("Remove Gobby's recorded /mcp Tailscale handler."),
            "dev" => Self {
                about: "Start the web UI development server with hot-reload (foreground).",
                options: "  -p, --port INTEGER  Dev server port
  -h, --host TEXT     Dev server host
  --help              Show this message and exit.\n",
                switches: &[],
                values: &[
                    ValueOption {
                        long: "--port",
                        short: Some("-p"),
                    },
                    ValueOption {
                        long: "--host",
                        short: Some("-h"),
                    },
                ],
            },
            "expose" => Self {
                about:
                    "Expose the web UI to this machine's Tailscale network and record the choice.",
                options: "  --port INTEGER RANGE  HTTPS port on this node that serves the tailnet-only Web
                        UI.  [default: 443; 1<=x<=65535]
  --help                Show this message and exit.\n",
                switches: &[],
                values: PORT,
            },
            "mcp-expose" => Self {
                about: "Expose only the /mcp route on this node, optionally over Funnel.",
                options: "  --port INTEGER RANGE  HTTPS port on this node. Tailscale Funnel allows only
                        443, 8443 and 10000.  [default: 443; 1<=x<=65535]
  --funnel              Publish /mcp on the public internet with Funnel. Use a
                        key from 'gobby auth key --mint'.
  --help                Show this message and exit.\n",
                switches: &["--funnel"],
                values: PORT,
            },
            _ => return None,
        })
    }
}

/// Runs the verb `name`, or returns `None` when there is no such verb.
pub(super) async fn run(
    name: &str,
    arguments: &[String],
    context: &OperatorContext,
) -> Option<OperatorOutput> {
    let verb = Verb::named(name)?;
    let command = format!("ui {name}");
    let usage = format!("Usage: gobby ui {name} [OPTIONS]\n");
    let click = Click {
        command: &command,
        usage: &usage,
    };
    let parsed = match click.parse(arguments, verb.switches, verb.values) {
        Ok(parsed) => parsed,
        Err(output) => return Some(output),
    };
    if parsed.has("--help") {
        let Verb { about, options, .. } = verb;
        return Some(click.help(&format!("\n  {about}\n\nOptions:\n{options}")));
    }
    Some(
        perform(name, &click, &parsed, context)
            .await
            .unwrap_or_else(|output| output),
    )
}

/// `Err` holds the output of a verb that ended early.
async fn perform(
    name: &str,
    click: &Click<'_>,
    parsed: &Arguments<'_>,
    context: &OperatorContext,
) -> Result<OperatorOutput, OperatorOutput> {
    let port = match name {
        "dev" => dev_port(click, parsed)?,
        _ => https_port(click, parsed)?,
    };
    click.exact_positions(&parsed.positions, &[])?;

    match name {
        "expose" | "mcp-expose" | "unexpose" | "mcp-unexpose" => {
            let mut line = vec!["ui".to_owned(), name.to_owned()];
            if name.ends_with("-expose") || name == "expose" {
                line.extend(["--port".to_owned(), port.to_string()]);
            }
            let switches = ["--funnel", "--forget"].into_iter();
            line.extend(switches.filter(|name| parsed.has(name)).map(str::to_owned));
            let gdaemon = context.gdaemon().map_err(OperatorOutput::from_error)?;
            let exit = gdaemon.run(line, &[]).await;
            Ok(OperatorOutput {
                exit: exit.map_err(OperatorOutput::from_error)?,
                ..OperatorOutput::default()
            })
        }
        "start" => start(&Settings::read(context).await?, context).await,
        "stop" => stop_server(context).await,
        "restart" => {
            let settings = Settings::read(context).await?;
            stop_recorded(context, settings.previous_web_dir.as_deref(), true);
            start(&settings, context).await
        }
        "status" => status(context).await,
        _ => {
            let web_dir = Settings::read(context).await?.web_dir;
            let web_dir = web_dir.ok_or_else(|| failed(NO_WEB_DIR))?;
            npm::install(&web_dir).await?;
            match name {
                "build" => npm::build(&web_dir).await,
                "dev" => {
                    let host = parsed.value("--host").unwrap_or("localhost");
                    npm::dev(&web_dir, host, port).await
                }
                _ => Ok(printed("Dependencies installed\n")),
            }
        }
    }
}

fn dev_port(click: &Click<'_>, parsed: &Arguments<'_>) -> Result<i64, OperatorOutput> {
    let Some(raw) = parsed.value("--port") else {
        return Ok(60889);
    };
    raw.trim().parse().map_err(|_| {
        click.usage_error(&format!(
            "Invalid value for '--port' / '-p': {} is not a valid integer.",
            python_repr(raw)
        ))
    })
}

fn https_port(click: &Click<'_>, parsed: &Arguments<'_>) -> Result<i64, OperatorOutput> {
    let Some(raw) = parsed.value("--port") else {
        return Ok(443);
    };
    let port = raw.trim().parse().map_err(|_| {
        click.usage_error(&format!(
            "Invalid value for '--port': {} is not a valid integer range.",
            python_repr(raw)
        ))
    })?;
    if !(1..=65535).contains(&port) {
        return Err(click.usage_error(&format!(
            "Invalid value for '--port': {port} is not in the range 1<=x<=65535."
        )));
    }
    Ok(port)
}

/// What `gdaemon ui settings` answers.
#[derive(Deserialize)]
struct Settings {
    enabled: bool,
    mode: String,
    host: String,
    port: u16,
    /// The web source folder, which holds `package.json`.
    web_dir: Option<PathBuf>,
    /// The folder a running server must have been started in to be stopped.
    previous_web_dir: Option<PathBuf>,
    log_file: PathBuf,
    daemon_port: u16,
    ws_port: u16,
}

impl Settings {
    async fn read(context: &OperatorContext) -> Result<Self, OperatorOutput> {
        ask_json(context, "settings").await
    }

    /// Whether the UI runs on its development server, and how the mode is shown.
    fn mode(&self) -> (bool, String) {
        if self.mode != "auto" {
            return (self.mode == "dev", self.mode.clone());
        }
        let dev = self.web_dir.is_some();
        let effective = if dev { "dev" } else { "production" };
        (dev, format!("auto -> {effective}"))
    }

    fn url(&self) -> String {
        format!("http://{}:{}", self.host, self.port)
    }
}

/// Stops the server that `ui.pid` records, which must have been started in `web_dir`. Blocks for
/// up to 5.5 s. Nothing else runs meanwhile.
fn stop_recorded(context: &OperatorContext, web_dir: Option<&Path>, quiet: bool) -> bool {
    let request = StopRequest {
        home: &context.gobby_home,
        web_dir,
        environment: &environment(),
        quiet,
    };
    tracing::subscriber::with_default(messages(), || stop(&request))
}

/// The JSON answer to `gdaemon ui <question>`.
async fn ask_json<T: DeserializeOwned>(
    context: &OperatorContext,
    question: &str,
) -> Result<T, OperatorOutput> {
    let answer = ask(context, question).await?;
    if answer.exit != 0 {
        // `gdaemon` has said why.
        return Err(OperatorOutput {
            exit: answer.exit,
            ..OperatorOutput::default()
        });
    }
    serde_json::from_str(&answer.stdout).map_err(|_| {
        failed(&format!(
            "Error: the answer of 'gdaemon ui {question}' cannot be read\n"
        ))
    })
}

/// Runs `gdaemon ui <question>` and returns what it printed.
async fn ask(context: &OperatorContext, question: &str) -> Result<OperatorOutput, OperatorOutput> {
    let gdaemon = context.gdaemon().map_err(OperatorOutput::from_error)?;
    let reply = gdaemon.read(["ui", question], &[]).await;
    let reply = reply.map_err(OperatorOutput::from_error)?;
    Ok(OperatorOutput {
        exit: reply.exit,
        stdout: String::from_utf8_lossy(&reply.stdout).into_owned(),
        ..OperatorOutput::default()
    })
}

async fn start(
    settings: &Settings,
    context: &OperatorContext,
) -> Result<OperatorOutput, OperatorOutput> {
    if !settings.enabled {
        return Err(failed(
            "Web UI is not enabled. Set ui.enabled: true in config.\n",
        ));
    }
    let (dev, _) = settings.mode();
    if !dev {
        return Ok(printed(
            "Production mode UI is served by the daemon automatically.\n\
             Ensure the daemon is running with 'gobby start'.\n",
        ));
    }
    if let Some(pid) = running_pid(&context.gobby_home, &SystemProcesses) {
        return Err(failed(&format!(
            "UI server is already running (PID: {pid})\n"
        )));
    }
    let Some(web_dir) = &settings.web_dir else {
        return Err(failed("Error: Web UI directory not found\n"));
    };
    let environment = environment();
    let request = SpawnRequest {
        host: &settings.host,
        port: settings.port,
        web_dir,
        previous_web_dir: settings.previous_web_dir.as_deref(),
        home: &context.gobby_home,
        log_file: &settings.log_file,
        daemon_port: settings.daemon_port,
        ws_port: settings.ws_port,
        environment: &environment,
    };
    let server = spawn(request, &()).with_subscriber(messages()).await;
    match server.and_then(|server| server.child.id()) {
        Some(pid) => Ok(printed(&format!(
            "UI dev server started (PID: {pid}) at {}\n",
            settings.url()
        ))),
        None => Err(failed("Failed to start UI server\n")),
    }
}

async fn stop_server(context: &OperatorContext) -> Result<OperatorOutput, OperatorOutput> {
    if running_pid(&context.gobby_home, &SystemProcesses).is_none() {
        return Ok(printed("UI server is not running\n"));
    }
    // The settings need the hub, which can be down.
    let web_dir: Option<PathBuf> = ask_json(context, "previous-web-dir").await?;
    if stop_recorded(context, web_dir.as_deref(), false) {
        Ok(printed("UI server stopped\n"))
    } else {
        Err(failed("Failed to stop UI server\n"))
    }
}

async fn status(context: &OperatorContext) -> Result<OperatorOutput, OperatorOutput> {
    let settings = Settings::read(context).await?;
    let mut text = if settings.enabled {
        let (dev, mode) = settings.mode();
        let server = match running_pid(&context.gobby_home, &SystemProcesses) {
            _ if !dev => format!(
                "  URL: http://localhost:{}/\n  Status: Served by daemon (check 'gobby status')\n",
                settings.daemon_port
            ),
            Some(pid) => format!(
                "  Status: Running (PID: {pid})\n  URL: {}\n",
                settings.url()
            ),
            None => "  Status: Stopped\n".to_owned(),
        };
        format!("Web UI: Enabled (mode: {mode})\n{server}")
    } else {
        "Web UI: Disabled\n".to_owned()
    };
    let exposure = ask(context, "exposure-status").await?;
    // It can quote what `tailscale` wrote.
    text.push_str(&escape_terminal_multiline(&exposure.stdout));
    Ok(OperatorOutput {
        exit: exposure.exit,
        ..printed(&text)
    })
}

fn environment() -> Environment {
    std::env::vars_os().collect()
}

/// Shows the library's warnings and errors as Python does: bare lines on standard error.
fn messages() -> impl Subscriber + Send + Sync {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_max_level(tracing::Level::WARN)
        .without_time()
        .with_level(false)
        .with_target(false)
        .with_ansi(false)
        .finish()
}

pub(super) fn printed(text: &str) -> OperatorOutput {
    OperatorOutput {
        stdout: text.to_owned(),
        ..OperatorOutput::default()
    }
}

pub(super) fn failed(text: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        stderr: text.to_owned(),
        ..OperatorOutput::default()
    }
}
