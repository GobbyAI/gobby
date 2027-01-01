//! The options of `gobby` itself, read as Click 8.4.2 reads them before it runs a command.
//!
//! Python source: `src/gobby/cli/__init__.py`. Parsing stops at the first word that is no option.
//! A parse error comes first, then `--help` or `--version`, whichever is named first, then the
//! check that the `--config` path exists, then the command.

use std::path::Path;

use super::click::{is_option, option_value_error, split_option};
use super::operator::OperatorOutput;
use super::option_suggestion::suggestion;
use super::rollback::python_repr;

const LONG_OPTIONS: [&str; 3] = ["--config", "--version", "--help"];

/// Python's commands with their help lines, in the order that its help lists them.
const COMMANDS: [(&str, &str); 53] = [
    ("agents", "Manage agent definitions and runs."),
    (
        "auth",
        "Manage web credentials, node enrollment, and API keys.",
    ),
    (
        "build-sweep",
        "Sweep orphaned cache trees and idle Cargo output in this...",
    ),
    ("clones", "Manage git clones for parallel development."),
    ("comms", "Manage communications channels and messages."),
    ("cron", "Manage cron jobs."),
    (
        "cutover",
        "Build and activate all schema-aware native binaries as...",
    ),
    ("datastores", "Manage hub-side shared datastores."),
    ("embeddings", "Embedding configuration commands."),
    ("feedback", "Session-feedback review loop."),
    ("files", "Operate on the hub-owned files home."),
    ("health", "Quick one-line daemon health check."),
    ("hooks", "Manage hook system configuration and testing."),
    (
        "hub-backup",
        "Back up every hub datastore and prove each artifact...",
    ),
    (
        "init",
        "Initialize a new Gobby project in the current directory.",
    ),
    (
        "install",
        "Install Gobby, or reinstall the named COMPONENTS of an...",
    ),
    ("mcp-proxy", "Manage MCP proxy servers and tools."),
    ("mcp-server", "Run stdio MCP server for AI CLI integration."),
    ("memory", "Manage Gobby memories."),
    (
        "merge",
        "Manage merge operations with AI-powered conflict resolution.",
    ),
    ("nodes", "Inspect the operator's nodes."),
    ("observations", "Inspect unmodeled transcript observations."),
    (
        "pack",
        "Pack all Gobby data into a portable archive for machine...",
    ),
    (
        "panes",
        "Arrange workspace panes and drive their terminals.",
    ),
    ("pipelines", "Manage Gobby pipelines."),
    ("plan", "Plan commands."),
    ("plans", "Manage DB-backed plan records."),
    ("postgres", "Manage the local PostgreSQL hub database."),
    ("projects", "Manage Gobby projects."),
    ("qdrant", "Manage Qdrant vector database service."),
    (
        "restart",
        "Restart the Python backend, or stop and start the full...",
    ),
    (
        "rollback",
        "List, pin and hold retained binary generations, and...",
    ),
    ("rules", "Manage Gobby rules."),
    ("schema", "Inspect or apply the hub schema migration chain."),
    (
        "secrets",
        "Manage encrypted secrets (API keys, tokens, etc.).",
    ),
    ("service", "Manage the Gobby daemon as an OS-level service."),
    ("sessions", "Manage Gobby sessions."),
    ("skills", "Manage Gobby skills."),
    ("start", "Start the Gobby daemon."),
    ("status", "Show Gobby daemon operational health dashboard."),
    ("stop", "Stop the Gobby daemon."),
    (
        "sync",
        "Sync bundled content (skills, prompts, rules, agents,...",
    ),
    ("tasks", "Manage development tasks."),
    ("test-quality", "Audit test quality."),
    ("test-types", "Audit Python test types."),
    ("tokens", "Inspect and repair token usage ledgers."),
    ("ui", "Web UI management and development commands."),
    ("uninstall", "Uninstall Gobby hooks and managed tools."),
    (
        "unpack",
        "Unpack a Gobby archive to restore data on a new machine.",
    ),
    (
        "variables",
        "Get and set session variables (defaults layered under...",
    ),
    ("webhooks", "Manage webhook endpoints."),
    ("workspaces", "Manage the daemon's workspaces."),
    (
        "worktrees",
        "Manage git worktrees for parallel development.",
    ),
];

/// Verbs that only the native command has. Python's help does not list them.
const NATIVE_COMMANDS: [&str; 3] = ["config", "lease", "wakes"];

/// The command that a line names, after the root options.
#[derive(Debug)]
pub(super) struct Invocation<'a> {
    pub(super) verb: &'a str,
    pub(super) arguments: &'a [String],
    /// The `--config` path, which exists.
    pub(super) config: Option<&'a str>,
}

/// Read the root options of `arguments`.
///
/// # Errors
///
/// Returns the complete answer when the line ends before a command: a help or version request, a
/// usage error, or no command.
pub(super) fn parse<'a>(
    arguments: &'a [String],
    cwd: &Path,
) -> Result<Invocation<'a>, OperatorOutput> {
    let (config, rest) = parse_options(arguments, cwd)?;
    let Some((verb, arguments)) = rest.split_first() else {
        return Err(misused("Missing command."));
    };
    if verb.starts_with('-') {
        // Only a word after `--`, or `-` itself. Click parses the rest again, so `-- --help`
        // still answers, and then finds no command of this name.
        parse_options(rest, cwd)?;
        return Err(unknown_command(verb));
    }
    Ok(Invocation {
        verb,
        arguments,
        config,
    })
}

/// The `--config` path and the words after the options.
fn parse_options<'a>(
    arguments: &'a [String],
    cwd: &Path,
) -> Result<(Option<&'a str>, &'a [String]), OperatorOutput> {
    let mut rest = arguments;
    let mut answer = None;
    let mut config = None;
    while let Some((word, after)) = rest.split_first() {
        if !is_option(word) {
            break;
        }
        rest = after;
        if word == "--" {
            break;
        }
        let (name, attached) = split_option(word);
        match name {
            "--help" | "--version" => {
                if attached.is_some() {
                    return Err(option_value_error(name, "does not take a value"));
                }
                answer.get_or_insert(name);
            }
            "--config" => {
                config = Some(match (attached, rest.split_first()) {
                    (Some(value), _) => value,
                    (None, Some((value, after))) => {
                        rest = after;
                        value.as_str()
                    }
                    (None, None) => return Err(option_value_error(name, "requires an argument")),
                });
            }
            _ => {
                let hint = if name.starts_with("--") {
                    suggestion(name, &LONG_OPTIONS)
                } else {
                    String::new()
                };
                return Err(misused(&format!(
                    "No such option {}.{hint}",
                    python_repr(name)
                )));
            }
        }
    }
    if let Some(name) = answer {
        return Err(OperatorOutput {
            stdout: if name == "--help" {
                help()
            } else {
                format!("gobby, version {}\n", env!("CARGO_PKG_VERSION"))
            },
            ..OperatorOutput::default()
        });
    }
    if let Some(path) = config {
        // Joining an empty path names the folder itself, which exists.
        if path.is_empty() || !cwd.join(path).exists() {
            return Err(misused(&format!(
                "Invalid value for '--config': Path {} does not exist.",
                python_repr(path)
            )));
        }
    }
    Ok((config, rest))
}

/// The `--config` path of a line that holds nothing else, which opens the workspace.
pub(super) fn config_alone<'a>(arguments: &'a [String], cwd: &Path) -> Option<&'a str> {
    match parse_options(arguments, cwd) {
        Ok((config, [])) => config,
        _ => None,
    }
}

/// Whether Python's help or the native command knows `verb`.
pub(super) fn is_command(verb: &str) -> bool {
    NATIVE_COMMANDS.contains(&verb) || COMMANDS.iter().any(|(name, _)| *name == verb)
}

/// Click's answer to a command that does not exist, with its suggestion when one applies.
pub(super) fn unknown_command(verb: &str) -> OperatorOutput {
    let names = COMMANDS.map(|(name, _)| name);
    misused(&format!(
        "No such command {}.{}",
        python_repr(verb),
        suggestion(verb, &names)
    ))
}

fn help() -> String {
    let mut text = String::from(
        "Usage: gobby [OPTIONS] COMMAND [ARGS]...\n\n  \
         Gobby - fleet management for AI coding agents.\n\n\
         Options:\n  \
         --config PATH  Path to custom configuration file\n  \
         --version      Show the version and exit.\n  \
         --help         Show this message and exit.\n\n\
         Commands:\n",
    );
    for (name, summary) in COMMANDS {
        text.push_str(&format!("  {name:<12}  {summary}\n"));
    }
    text
}

/// Click's usage error for the root command.
fn misused(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 2,
        stderr: format!(
            "Usage: gobby [OPTIONS] COMMAND [ARGS]...\n\
             Try 'gobby --help' for help.\n\nError: {message}\n"
        ),
        ..OperatorOutput::default()
    }
}
