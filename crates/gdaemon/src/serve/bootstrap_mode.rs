//! Check and parse the same bootstrap file before starting the daemon.

use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use anyhow::{Result, anyhow, ensure};
use gobby_core::bootstrap::{HubDatabaseBootstrap, parse_hub_database_bootstrap};

pub(super) fn read_bootstrap_file(path: &Path) -> Result<Option<HubDatabaseBootstrap>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(read_error(path, error)),
    };
    parse_opened_bootstrap(file, path)
}

/// Check the mode and parse the contents of the open bootstrap file.
/// The path is used only in diagnostics because it may now name a different file.
pub fn parse_opened_bootstrap(mut file: File, path: &Path) -> Result<Option<HubDatabaseBootstrap>> {
    let mode = file
        .metadata()
        .map_err(|error| anyhow!("cannot stat bootstrap.yaml: {error}"))?
        .permissions()
        .mode()
        & 0o777;
    ensure!(
        mode == 0o600,
        "bootstrap.yaml permissions must be 0600 (owner read/write only): file has {mode:#04o}"
    );

    let mut contents = String::new();
    file.read_to_string(&mut contents)
        .map_err(|error| read_error(path, error))?;
    parse_hub_database_bootstrap(&contents)
        .map_err(|error| anyhow!("failed to parse {}: {error}", path.display()))
}

fn read_error(path: &Path, error: io::Error) -> anyhow::Error {
    anyhow!(
        "failed to read Gobby bootstrap at {}: {error}",
        path.display()
    )
}
