//! Dormant node-side file facts for `checkout.read`.

use std::path::Path;

use crate::node_commands::checkout_read::{CheckoutReadResult, FilesQuery};

fn read_files(
    _cwd: &Path,
    _home: &Path,
    _gobby_home: &Path,
    _temp_dir: &Path,
    _query: FilesQuery,
) -> Result<CheckoutReadResult, &'static str> {
    Err("unknown_command")
}

#[cfg(test)]
mod tests;
