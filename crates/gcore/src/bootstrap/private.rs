//! Bootstrap admission for operator startup commands.

use std::fs::{File, OpenOptions};
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, ensure};

use super::{HubDatabaseBootstrap, parse_hub_database_bootstrap};

/// Read a regular bootstrap file, with its permissions checked on the open handle.
pub fn read(path: &Path) -> Result<HubDatabaseBootstrap> {
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;

    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = options
        .open(path)
        .context("bootstrap.yaml cannot be opened")?;
    let text = read_contents(file, 0o7777)?;
    parse_hub_database_bootstrap(&text)?.context("bootstrap.yaml must be a mapping")
}

/// Read an open bootstrap using Python's owner read/write permission mask.
pub fn read_legacy_contents(file: File) -> Result<String> {
    read_contents(file, 0o777)
}

fn read_contents(mut file: File, mask: u32) -> Result<String> {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    let metadata = file
        .metadata()
        .context("bootstrap.yaml cannot be inspected")?;
    ensure!(metadata.is_file(), "bootstrap.yaml must be a regular file");
    #[cfg(unix)]
    {
        let mode = metadata.permissions().mode() & mask;
        ensure!(
            mode == 0o600,
            "bootstrap.yaml permissions must be 0600 (owner read/write only): file has {mode:#04o}"
        );
    }
    #[cfg(not(unix))]
    let _ = mask;
    let mut text = String::new();
    file.read_to_string(&mut text)
        .context("bootstrap.yaml cannot be read")?;
    Ok(text)
}
