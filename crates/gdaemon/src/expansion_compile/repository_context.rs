use std::os::fd::OwnedFd;

use anyhow::Result;

#[derive(Clone, Copy)]
struct ByteLimits {
    per_file: usize,
    total: usize,
}

#[derive(Default)]
struct FileContext {
    prompt: String,
}

async fn collect_files(
    _root: &OwnedFd,
    _paths: &[&str],
    limits: ByteLimits,
) -> Result<FileContext> {
    let _ = (limits.per_file, limits.total);
    Ok(FileContext::default())
}

#[cfg(test)]
mod tests;
