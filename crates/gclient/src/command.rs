//! One-shot workspace commands. Parsing is kept separate from the TUI startup parser.

mod agents;
mod auth;
mod build_sweep;
pub(crate) mod click;
pub mod comms;
pub mod config;
pub mod cron;
pub mod cutover;
pub mod daemon_probe;
pub mod datastores;
mod embeddings;
mod feedback;
mod files;
pub mod gdaemon_exec;
pub mod health;
mod help;
pub mod hooks;
pub mod hub_backup;
mod init;
pub mod install;
pub mod install_assets;
pub mod lease;
pub mod mcp_proxy;
pub mod memory;
mod merge;
mod nodes;
mod observations;
#[cfg(unix)]
mod offline_operation;
pub mod operator;
pub mod operator_dispatch;
mod option_suggestion;
pub mod pack;
mod panes;
mod pipelines;
mod plans;
pub mod postgres;
pub mod postgres_admin;
pub mod postgres_backup;
pub mod protected_runs;
mod provider_hooks;
pub mod qdrant;
mod refs;
pub mod restart;
pub mod rollback;
mod root_options;
pub mod rules;
pub mod schema;
mod secrets;
pub mod service;
pub mod sessions;
pub mod skills;
pub mod start;
pub mod status;
pub mod stop;
mod sync;
mod tokens;
mod ui;
mod variables;
mod verbs;
pub(crate) mod wakes;
mod webhooks;
mod workspaces;
mod worktrees;

use gobby_core::bootstrap::{read_files_home_view, DatastoreMode};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

#[derive(Debug, Clone, Default)]
pub struct CommandEnv {
    pub pane_ref: Option<String>,
    pub workspace_id: Option<String>,
    pub tab_id: Option<String>,
}

impl CommandEnv {
    pub fn from_process() -> Self {
        Self {
            pane_ref: std::env::var("GOBBY_PANE_REF")
                .ok()
                .filter(|s| !s.is_empty()),
            workspace_id: std::env::var("GOBBY_WORKSPACE_ID")
                .ok()
                .filter(|s| !s.is_empty()),
            tab_id: std::env::var("GOBBY_TAB_ID").ok().filter(|s| !s.is_empty()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandError {
    pub code: i32,
    pub message: String,
}

impl CommandError {
    fn usage(message: impl Into<String>) -> Self {
        Self {
            code: 2,
            message: message.into(),
        }
    }

    fn connection(message: impl Into<String>) -> Self {
        Self {
            code: 3,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone)]
struct Parsed {
    verb: String,
    positions: Vec<String>,
    values: BTreeMap<String, String>,
    switches: BTreeSet<String>,
}

impl Parsed {
    fn take(&mut self, name: &str) -> Option<String> {
        self.values.remove(name)
    }

    fn switch(&mut self, name: &str) -> bool {
        self.switches.remove(name)
    }

    fn position(&mut self) -> Option<String> {
        if self.positions.is_empty() {
            None
        } else {
            Some(self.positions.remove(0))
        }
    }

    fn finish(&self) -> Result<(), CommandError> {
        if self.values.is_empty() && self.switches.is_empty() && self.positions.is_empty() {
            return Ok(());
        }
        Err(CommandError::usage(format!(
            "unexpected arguments for {}",
            self.verb
        )))
    }
}

const VALUE_FLAGS: &[&str] = &[
    "--workspace",
    "--project",
    "--name",
    "--cmd",
    "--daemon-url",
    "--token-file",
    "--lines",
    "--pattern",
    "--timeout",
    "--interval",
    "--tab-ref",
    "--kind",
    "--layout",
    "--to-tab",
    "--beside",
];
const SWITCH_FLAGS: &[&str] = &[
    "--json", "--right", "--down", "--enter", "--help", "-h", "--direct",
];

fn parse(args: Vec<String>) -> Result<Parsed, CommandError> {
    let mut args = args.into_iter();
    let verb = args
        .next()
        .ok_or_else(|| CommandError::usage("missing verb"))?;
    if !help::is_verb(&verb) {
        return Err(CommandError::usage(format!("unknown verb: {verb}")));
    }
    let mut parsed = Parsed {
        verb,
        positions: Vec::new(),
        values: BTreeMap::new(),
        switches: BTreeSet::new(),
    };
    while let Some(arg) = args.next() {
        if arg == "--" {
            parsed.positions.extend(args);
            break;
        }
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(a, b)| (a, Some(b)));
        if VALUE_FLAGS.contains(&flag) {
            let value = inline
                .map(str::to_owned)
                .or_else(|| args.next())
                .ok_or_else(|| CommandError::usage(format!("{flag} requires a value")))?;
            if value.is_empty() || (inline.is_none() && value.starts_with("--")) {
                return Err(CommandError::usage(format!("{flag} requires a value")));
            }
            if parsed.values.insert(flag.to_owned(), value).is_some() {
                return Err(CommandError::usage(format!("{flag} repeated")));
            }
        } else if SWITCH_FLAGS.contains(&flag) && inline.is_none() {
            if !parsed.switches.insert(flag.to_owned()) {
                return Err(CommandError::usage(format!("{flag} repeated")));
            }
        } else if arg.starts_with('-') {
            return Err(CommandError::usage(format!("unknown option: {arg}")));
        } else {
            parsed.positions.push(arg);
        }
    }
    Ok(parsed)
}

pub fn is_verb(first: &str) -> bool {
    !first.is_empty() && !first.starts_with('-')
}

/// Return the documented process status; the caller decides when to exit.
/// Errors go to stderr prefixed with the verb, so a caller sees which
/// command failed.
pub fn dispatch(args: Vec<String>, env: CommandEnv) -> i32 {
    let verb = args.first().cloned().unwrap_or_default();
    match dispatch_inner(args, env) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("gclient {verb}: {}", error.message);
            error.code
        }
    }
}

fn dispatch_inner(args: Vec<String>, env: CommandEnv) -> Result<i32, CommandError> {
    let mut parsed = parse(args)?;
    if parsed.switch("--help") | parsed.switch("-h") {
        print!("{}", help::verb(&parsed.verb).unwrap_or_else(help::table));
        return Ok(0);
    }
    if parsed.verb == "help" {
        // Help takes the options every verb takes and ignores them.
        parsed.switch("--json");
        for option in ["--workspace", "--daemon-url", "--token-file"] {
            parsed.take(option);
        }
        let text = match parsed.position() {
            Some(verb) => help::verb(&verb)
                .ok_or_else(|| CommandError::usage(format!("unknown verb: {verb}")))?,
            None => help::table(),
        };
        parsed.finish()?;
        print!("{text}");
        return Ok(0);
    }
    let json = parsed.switch("--json");
    let output = if parsed.switch("--direct") {
        if !matches!(parsed.verb.as_str(), "send-keys" | "capture-pane") {
            return Err(CommandError::usage(
                "--direct requires send-keys or capture-pane",
            ));
        }
        if ["--daemon-url", "--token-file", "--workspace"]
            .iter()
            .any(|flag| parsed.values.contains_key(*flag))
        {
            return Err(CommandError::usage(
                "--direct uses the local terminal host and a pane reference",
            ));
        }
        #[cfg(unix)]
        {
            let action = verbs::Action::parse(parsed, &CommandEnv::default())?;
            command_runtime()?.block_on(direct_pane::run(action))?
        }
        #[cfg(not(unix))]
        return Err(CommandError::usage(
            "--direct requires a local Unix terminal host",
        ));
    } else {
        run_daemon_action(&env, parsed)?
    };
    if json {
        println!(
            "{}",
            serde_json::to_string(&output.result)
                .map_err(|e| CommandError::connection(e.to_string()))?
        );
    } else if !output.plain.is_empty() {
        println!("{}", output.plain);
    }
    Ok(output.status)
}

fn run_daemon_action(
    env: &CommandEnv,
    mut parsed: Parsed,
) -> Result<verbs::CommandOutput, CommandError> {
    let daemon_url = parsed.take("--daemon-url");
    let token_file = parsed.take("--token-file").map(PathBuf::from);
    let action = verbs::Action::parse(parsed, env)?;
    if action.acts_on_panes()
        && read_files_home_view()
            .map_err(|error| CommandError::connection(format!("cannot read bootstrap: {error}")))?
            .datastore_mode
            == DatastoreMode::Remote
    {
        return Err(CommandError {
            code: 1,
            message: "workspace and pane verbs do not run on a node yet; they would act on the hub host's panes. Gobby task #20202 (remote terminal attach) brings them to nodes.".to_owned(),
        });
    }
    let url = match daemon_url {
        Some(url) => url,
        None => gobby_core::daemon_url::daemon_url()
            .map_err(|error| CommandError::connection(error.to_string()))?,
    };
    let token = match token_file {
        Some(path) => std::fs::read_to_string(&path)
            .map(|s| s.trim().to_owned())
            .map_err(|e| CommandError::connection(format!("token file {}: {e}", path.display())))?,
        None => gobby_core::local_token::read_api_key()
            .map_err(|e| CommandError::connection(e.to_string()))?,
    };
    if token.is_empty() {
        return Err(CommandError::connection("daemon credential is empty"));
    }
    command_runtime()?.block_on(action.run(&url, &token))
}

fn command_runtime() -> Result<tokio::runtime::Runtime, CommandError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| CommandError::connection(e.to_string()))
}

#[cfg(unix)]
#[path = "command/direct_pane.rs"]
mod direct_pane;

#[cfg(test)]
#[path = "command/tests.rs"]
mod tests;
