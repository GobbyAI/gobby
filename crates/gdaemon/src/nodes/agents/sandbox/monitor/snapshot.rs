use gobby_core::durable_file::FileLock;
use std::{fs::File, io};

#[derive(Clone, Copy)]
pub enum BacklogKind {
    Pending,
    Active,
}

pub struct RetainedBacklog {
    pub source: File,
    pub source_name: String,
    pub retained_name: String,
}

pub fn retain_backlog_snapshot(
    _monitor: &File,
    _retention: &File,
    _lock: &FileLock,
    _run_key: &str,
    _kind: BacklogKind,
    _limit: u64,
) -> io::Result<Option<RetainedBacklog>> {
    Ok(None)
}

#[cfg(test)]
mod tests;
