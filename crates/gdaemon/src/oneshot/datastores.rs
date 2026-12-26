//! `gdaemon datastores`: exposes the datastores, or rotates one datastore password.

use std::path::{Path, PathBuf};

use gobby_core::child::{CancelSignal, ProviderEnvironment};
use gobby_maintenance::rotation::{FalkorDbStore, RotationError};

use super::{Caller, not_ported};

#[cfg(all(test, unix))]
mod tests;

#[derive(Debug, clap::Args)]
pub struct Options {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, clap::Subcommand)]
enum Action {
    /// Bind the services to a Tailscale address, and publish the name that clients dial.
    Expose {
        /// The directory with the compose template and the pg_search pins.
        #[arg(long)]
        assets: PathBuf,
        #[arg(long, allow_hyphen_values = true)]
        bind: String,
        #[arg(long, allow_hyphen_values = true)]
        host: String,
    },
    /// Store a new password for one service.
    RotatePassword { service: Service },
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum Service {
    Postgres,
    Falkordb,
}

pub fn run(_options: Options, caller: Caller) -> i32 {
    not_ported("datastores", caller)
}

/// Runs the action when `refusal` does not refuse its operation. A refusal or a failure goes to
/// stderr with exit 1, and a command that does not fit this machine with exit 2.
pub fn run_admitted(_options: Options, _refusal: impl FnOnce(&str) -> Option<&'static str>) -> i32 {
    crate::logging::raw_stderr("not written yet");
    1
}

/// Does the action on the hub that `home` names, and returns the line that reports its success.
async fn perform(
    _action: Action,
    _home: &Path,
    _environment: &ProviderEnvironment,
    _cancel: &CancelSignal,
) -> Result<String, RotationError> {
    Err(RotationError::Failed("not written yet".to_owned()))
}

/// The settings and secrets of the hub that `home` names.
pub struct DatastoreHub<'a> {
    pub home: &'a Path,
}

impl DatastoreHub<'_> {
    /// Stores the endpoints for `host` in one change.
    pub async fn publish_endpoints(&self, _host: &str) -> Result<(), String> {
        Err("not written yet".to_owned())
    }
}

impl FalkorDbStore for DatastoreHub<'_> {
    async fn store_password(&self, _password: &str) -> Result<(), String> {
        Err("not written yet".to_owned())
    }
}
