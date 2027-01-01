//! The operator command table used by `gobby` and the terminal client's wake reset.
//!
//! The name selects a presentation and keeps these verbs dormant until the operator switch. It
//! is never an authority: a verb that changes something asks for its caller's admission itself.
//!
//! Each verb owns one module with
//! `pub async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput`,
//! where `arguments` holds the words after the verb. A verb that is not ported yet answers
//! through [`not_ported`].

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};

use gobby_core::bootstrap::{self, DaemonEndpoint};

use super::comms::Console;
use super::feedback;
use super::gdaemon_exec::Gdaemon;
use super::observations;
use super::operator::{projects, tasks, OperatorClient, OperatorOutput};
use super::plans;
use super::root_options::{self, Invocation};
use super::{
    comms, config, cron, cutover, datastores, health, hooks, hub_backup, lease, mcp_proxy, memory,
    pack, postgres, postgres_admin, postgres_backup, qdrant, restart, rollback, rules, schema,
    service, sessions, skills, start, status, stop, workspaces, worktrees, CommandError,
};

#[cfg(test)]
#[path = "../../tests/plans_verb.rs"]
mod plans_tests;

#[cfg(test)]
#[path = "../../tests/plan_coverage_verb.rs"]
mod plan_coverage_tests;

#[path = "plan_coverage.rs"]
mod plan_coverage;

/// The program name that reads operator verbs.
const OPERATOR_PROGRAM: &str = "gobby";

/// What a verb reads from its process. Tests build one instead of changing the environment.
#[derive(Debug, Clone)]
pub struct OperatorContext {
    pub cwd: PathBuf,
    pub gobby_home: PathBuf,
    /// The literal root `--config` selection, if supplied.
    pub config_path: Option<PathBuf>,
    /// The managed binaries that promotions replace, as Python's `native_bin_dir`.
    pub bin_dir: PathBuf,
    /// `PATH`, searched for a `gdaemon` that `bin_dir` does not hold.
    pub search_path: Option<OsString>,
    /// `$GOBBY_SESSION_ID`.
    pub session: Option<String>,
    /// The daemon to ask, instead of the one that the environment and bootstrap file name.
    pub daemon_url: Option<String>,
    /// Where Cargo is told to build, as Python's `cargo_release_dir`. Relative to `cwd`.
    pub cargo_target_dir: Option<OsString>,
}

impl OperatorContext {
    /// # Errors
    ///
    /// Fails when the working directory or the user's home cannot be found.
    pub fn from_process() -> Result<Self, CommandError> {
        let failed = |error: String| CommandError::connection(format!("Error: {error}"));
        Ok(Self {
            cwd: std::env::current_dir().map_err(|error| failed(error.to_string()))?,
            gobby_home: gobby_core::gobby_home().map_err(|error| failed(error.to_string()))?,
            config_path: None,
            bin_dir: gobby_core::installed_set::native_bin_dir()
                .ok_or_else(|| failed("cannot determine home directory".into()))?,
            search_path: std::env::var_os("PATH"),
            session: std::env::var("GOBBY_SESSION_ID").ok(),
            daemon_url: None,
            cargo_target_dir: ["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"]
                .into_iter()
                .filter_map(std::env::var_os)
                // Only spaces count as unset. A name that is not UTF-8 is taken as it is.
                .map(|value| match value.to_str() {
                    Some(text) => text.trim().into(),
                    None => value,
                })
                .find(|value| !value.is_empty()),
        })
    }

    pub fn bootstrap_path(&self) -> Cow<'_, Path> {
        self.config_path.as_deref().map_or_else(
            || Cow::Owned(bootstrap::bootstrap_path_in(&self.gobby_home)),
            Cow::Borrowed,
        )
    }

    pub(super) fn daemon_endpoint(&self) -> anyhow::Result<DaemonEndpoint> {
        match &self.config_path {
            Some(path) => bootstrap::read_selected_daemon_endpoint(path),
            None => bootstrap::read_daemon_endpoint_at(&self.bootstrap_path()),
        }
    }

    pub(super) fn daemon_api_key(&self) -> Option<String> {
        gobby_core::local_token::read_api_key_for_bootstrap(&self.bootstrap_path()).ok()
    }

    /// The daemon's address.
    ///
    /// # Errors
    ///
    /// Fails when the bootstrap file names no usable address.
    pub fn daemon_url(&self) -> Result<String, CommandError> {
        match &self.daemon_url {
            Some(url) => Ok(url.clone()),
            None => gobby_core::daemon_url::daemon_url_for_bootstrap(
                &self.bootstrap_path(),
                self.config_path.is_some(),
            )
            .map_err(|error| CommandError {
                code: if self.config_path.is_some() { 1 } else { 3 },
                message: format!("Error: {error}"),
            }),
        }
    }

    /// A client for the daemon. Without a readable credential its requests carry none and the
    /// daemon refuses them, so a verb's help and usage errors need no credential.
    ///
    /// # Errors
    ///
    /// Fails on an unusable daemon address or credential.
    pub fn client(&self) -> Result<OperatorClient, CommandError> {
        OperatorClient::for_operator_context(
            &self.daemon_url()?,
            &self.gobby_home,
            &self.bootstrap_path(),
        )
    }

    /// The installed `gdaemon`, for its one-shot subcommands. It is the one that a promotion
    /// replaces, so that both use the same generation.
    ///
    /// # Errors
    ///
    /// Exits 3 when there is none.
    pub fn gdaemon(&self) -> Result<Gdaemon, CommandError> {
        Gdaemon::find(&self.bin_dir, self.search_path.as_deref())
            .map(|daemon| daemon.with_config_path(self.config_path.clone()))
    }
}

/// Whether `program`, the first word of the process's command line, reads operator verbs.
pub fn is_operator_program(program: &OsStr) -> bool {
    let Some(name) = Path::new(program).file_name().and_then(OsStr::to_str) else {
        return false;
    };
    if cfg!(windows) {
        let name = name.to_ascii_lowercase();
        return name.strip_suffix(".exe").unwrap_or(&name) == OPERATOR_PROGRAM;
    }
    name == OPERATOR_PROGRAM
}

/// The bootstrap file with which these operator words open the workspace: `--config FILE` alone.
pub fn workspace_bootstrap(arguments: &[String]) -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    root_options::config_alone(arguments, &cwd).map(|path| cwd.join(path))
}

/// Runs `gobby ARGUMENTS`, prints its output and returns its exit code.
pub fn dispatch(arguments: &[String]) -> i32 {
    let output = OperatorContext::from_process()
        .and_then(|context| {
            if let Ok(Invocation {
                verb: "mcp-server",
                arguments,
                config: Some(path),
            }) = root_options::parse(arguments, &context.cwd)
            {
                crate::mcp_server::launch(arguments, Some(&context.cwd.join(path)));
            }
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| CommandError::connection(format!("Error: {error}")))?;
            Ok(runtime.block_on(run(arguments, &context)))
        })
        .unwrap_or_else(OperatorOutput::from_error);
    // A reader that closed the pipe has all it wants; the verb's exit code still stands.
    let _ = std::io::stdout().write_all(output.stdout.as_bytes());
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().write_all(output.stderr.as_bytes());
    output.exit
}

/// Runs one operator command line.
pub async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    let Invocation {
        verb,
        arguments: rest,
        config: config_file,
    } = match root_options::parse(arguments, &context.cwd) {
        Ok(invocation) => invocation,
        Err(answer) => return answer,
    };
    let selected = config_file.map(|path| OperatorContext {
        config_path: Some(context.cwd.join(path)),
        ..context.clone()
    });
    let context = selected.as_ref().unwrap_or(context);
    match verb {
        "agents" => super::agents::run(rest, context).await,
        "auth" => super::auth::run(rest, context).await,
        "build-sweep" => super::build_sweep::run(rest, context).await,
        "config" => config::run(rest, context).await,
        "cutover" => cutover::run(rest, context).await,
        "files" => super::files::run(rest, context).await,
        "datastores" => datastores::run(rest, context).await,
        "embeddings" => super::embeddings::run_operator(rest, context).await,
        "feedback" => feedback::run(rest, context).await,
        "health" => health::run(rest, context).await,
        "hooks" => hooks::run_operator(rest, context).await,
        "hub-backup" => hub_backup::run(rest, context).await,
        "init" => super::init::run(rest, context).await,
        "install" => super::provider_hooks::install(rest, context).await,
        "lease" => lease::run(rest, context).await,
        "mcp-proxy" => mcp_proxy::run_operator(rest, context).await,
        "memory" => memory::run_operator(rest, context).await,
        "merge" => super::merge::run(rest, context).await,
        "nodes" => super::nodes::run(rest, context).await,
        "observations" => observations::run(rest, context).await,
        "pack" => pack::run(rest, context).await,
        "panes" => super::panes::run(rest, context).await,
        "pipelines" => super::pipelines::run(rest, context).await,
        "plan" => plan_coverage::run(rest, context).await,
        // Three modules answer for this group, so that each has one owner. `postgres` owns the
        // group's own help and usage errors.
        "postgres" => match rest.first().map(String::as_str) {
            Some("backup" | "restore") => postgres_backup::run(rest, context).await,
            Some("force-revoke-run" | "repair-code-index" | "scoped-roles") => {
                postgres_admin::run(rest, context).await
            }
            _ => postgres::run(rest, context).await,
        },
        "qdrant" => qdrant::run(rest, context).await,
        "restart" => restart::run(rest, context).await,
        "rollback" => rollback::run_operator(rest, context).await,
        "rules"
            if matches!(
                rest.first().map(String::as_str),
                Some("import" | "export" | "audit")
            ) =>
        {
            rules::run_file_verb(rest, context).await
        }
        "schema" => schema::run(rest, context).await,
        "secrets" => super::secrets::run(rest, context).await,
        "service" => service::run(rest, context).await,
        "skills" => skills::run_operator(rest, context).await,
        "start" => start::run(rest, context).await,
        "status" => status::run(rest, context).await,
        "stop" => stop::run(rest, context).await,
        "sync" => super::sync::run(rest, context).await,
        "tasks" if rest.first().is_some_and(|command| command == "backup") => {
            tasks::backup::run(&rest[1..], context).await
        }
        "tokens" => super::tokens::run(rest, context).await,
        "ui" => super::ui::run(rest, context).await,
        "uninstall" => super::provider_hooks::uninstall(rest, context).await,
        "unpack" => pack::run_unpack(rest, context).await,
        "variables" => super::variables::run(rest, context).await,
        "wakes" => super::wakes::run(rest, context).await,
        "webhooks" => super::webhooks::run(rest, context).await,
        "workspaces" => workspaces::run(rest, context).await,
        "worktrees" => worktrees::run(rest, context).await,
        "comms" | "cron" | "plans" | "projects" | "rules" | "sessions" | "tasks" => {
            match context.client() {
                Ok(client) => run_with_client(verb, rest, context, &client).await,
                Err(error) => OperatorOutput::from_error(error),
            }
        }
        _ if root_options::is_command(verb) => not_ported(verb),
        _ => root_options::unknown_command(verb),
    }
}

/// The verbs that were ported before this table and take a ready client.
async fn run_with_client(
    verb: &str,
    arguments: &[String],
    context: &OperatorContext,
    client: &OperatorClient,
) -> OperatorOutput {
    let cwd = &context.cwd;
    match verb {
        "comms" => match Console::stdin() {
            Ok(mut console) => comms::run(arguments, client, &mut console).await,
            Err(error) => {
                OperatorOutput::from_error(CommandError::connection(format!("Error: {error}")))
            }
        },
        "cron" => cron::run(arguments, cwd, client).await,
        "plans" => plans::run(arguments, cwd, client).await,
        "projects" => projects::run(arguments, cwd, &context.gobby_home, client).await,
        "rules" => rules::run(arguments, cwd, client).await,
        "sessions" => sessions::run(arguments, cwd, client).await,
        _ => tasks::run(arguments, cwd, client).await,
    }
}

/// The answer of a command whose native code has not landed. `command` follows `gobby`.
pub(super) fn not_ported(command: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        stderr: format!("Error: gobby {command} is not ported yet.\n"),
        ..OperatorOutput::default()
    }
}
