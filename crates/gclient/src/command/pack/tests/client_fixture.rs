//! Runs one real `unpack` transaction for gdaemon's `full_daemon::archive_client` row.
//!
//! The entry does nothing unless that row names its private folder. It calls the shipped stop and
//! start. The start's dependency check is left out: a private home has no Impeccable runtime.

use std::path::{Path, PathBuf};

use anyhow::{ensure, Context as _, Result};
use gobby_core::activation::account_home;

use crate::command::offline_operation::original_daemon_gone;
use crate::command::operator::OperatorOutput;
use crate::command::operator_dispatch::OperatorContext;
use crate::command::pack::{error, stop_for_archive, transact, Verb};
use crate::command::start;

const ROOT: &str = "GOBBY_TEST_ARCHIVE_CLIENT_ROOT";
const ARGUMENTS: &str = "GOBBY_TEST_ARCHIVE_CLIENT_ARGV";
/// The service label is fixed, so on a machine whose own Gobby service is loaded the stop sees
/// that service. It has another Gobby home than this row's private one, so the stop cannot confirm
/// it and says this. Only this exact text passes, and only once the original daemon is gone:
/// every other failed stop must fail the row.
const LOADED_SERVICE: &str = "incomplete stop: the admitted daemon exited. Service shutdown is \
     unconfirmed: the Gobby service belongs to another Gobby home";

/// The folder that `name` gives, when it lies below the row's private folder.
fn private_folder(name: &str, root: &Path) -> Result<PathBuf> {
    let folder = PathBuf::from(std::env::var_os(name).with_context(|| format!("{name} is unset"))?);
    let folder = folder.canonicalize()?;
    ensure!(
        folder != root && folder.starts_with(root),
        "{name} is outside the private folder"
    );
    Ok(folder)
}

/// Refuses every environment in which the stop could reach the account's own service.
fn private_context(root: &Path) -> Result<OperatorContext> {
    let account = account_home()
        .context("the account home is unknown")?
        .canonicalize()?;
    ensure!(
        !account.starts_with(root),
        "the private folder holds the account home"
    );
    let home = private_folder("HOME", root)?;
    ensure!(home != account, "HOME is the account home");
    ensure!(
        !home
            .join("Library/LaunchAgents/com.gobby.daemon.plist")
            .exists(),
        "HOME holds a service unit"
    );
    ensure!(
        std::env::var_os("XDG_CONFIG_HOME").is_none(),
        "XDG_CONFIG_HOME is set"
    );
    ensure!(
        std::env::var_os("GOBBY_TEST_PROTECT").is_some_and(|value| value == "1"),
        "GOBBY_TEST_PROTECT is not 1"
    );
    Ok(OperatorContext {
        cwd: std::env::current_dir()?,
        gobby_home: private_folder("GOBBY_HOME", root)?,
        bin_dir: private_folder("GOBBY_NATIVE_BIN_DIR", root)?,
        search_path: std::env::var_os("PATH"),
        session: None,
        daemon_url: None,
        config_path: None,
        cargo_target_dir: None,
    })
}

#[tokio::test]
async fn archive_client_fixture() -> Result<()> {
    let Some(root) = std::env::var_os(ROOT) else {
        return Ok(());
    };
    let context = private_context(&Path::new(&root).canonicalize()?)?;
    let arguments: Vec<String> = serde_json::from_str(&std::env::var(ARGUMENTS)?)?;
    let output = transact(
        Verb::Unpack,
        &arguments,
        &context,
        async |original, bootstrap, interrupt| {
            let stopped = stop_for_archive(&context, original, bootstrap, interrupt).await;
            let only_loaded_service =
                stopped.exit != 0 && stopped.stderr == error(LOADED_SERVICE).stderr;
            let pid_file = context.gobby_home.join("gobby.pid");
            if only_loaded_service
                && matches!(
                    original_daemon_gone(pid_file, original.clone()).await,
                    Ok(true)
                )
            {
                return OperatorOutput {
                    stdout: "fixture: another Gobby service is loaded on this machine\n".to_owned(),
                    ..OperatorOutput::default()
                };
            }
            stopped
        },
        async || start::start_without_dependency_check(&context).await,
    )
    .await;
    print!("{}", output.stdout);
    eprint!("{}", output.stderr);
    std::process::exit(output.exit)
}
