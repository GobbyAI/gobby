use std::io;
use std::path::Path;
use std::time::SystemTime;

use crate::durable_file::FileLock;

pub struct GenerationLock {
    _lock: Option<FileLock>,
}

impl GenerationLock {
    pub fn acquire(_bin_dir: &Path) -> io::Result<Self> {
        Ok(Self { _lock: None })
    }

    pub fn retain_outgoing(
        &self,
        _members: &[&str],
        _now: SystemTime,
    ) -> io::Result<Option<String>> {
        Ok(None)
    }

    pub fn record_promotion(
        &self,
        _members: &[&str],
        _source_commit: Option<&str>,
        _source_commits: &[(&str, Option<&str>)],
        _now: SystemTime,
    ) -> io::Result<()> {
        Ok(())
    }
}

pub fn retain_outgoing(
    _bin_dir: &Path,
    _members: &[&str],
    _now: SystemTime,
) -> io::Result<Option<String>> {
    Ok(None)
}

pub fn retention_refusal(_bin_dir: &Path, _now: SystemTime) -> Option<String> {
    None
}
