use std::io;
use std::path::{Path, PathBuf};

pub fn asset_members(_workspace: &Path, _asset_root: &Path) -> io::Result<Vec<PathBuf>> {
    Ok(Vec::new())
}

pub fn require_manifest_member(_members: &[PathBuf], _candidate: &Path) -> io::Result<()> {
    Ok(())
}
