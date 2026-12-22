//! Explicit, caller-local diagnostics. Failures never change a persisted result.

#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
#[cfg(unix)]
use std::time::{Duration, SystemTime};

pub(crate) fn write_debug(kind: &str, result: &serde_json::Value) {
    match write_bundle(kind, result) {
        Ok(path) => eprintln!("Diagnostic bundle: {}", path.display()),
        Err(error) => eprintln!("Diagnostic write failed (result remains available): {error:#}"),
    }
}

/// A bundle is written only where it can be made owner-only; elsewhere it is refused.
#[cfg(not(unix))]
fn write_bundle(_kind: &str, _result: &serde_json::Value) -> anyhow::Result<std::path::PathBuf> {
    anyhow::bail!("diagnostic bundles require Unix owner-only permissions; none was written")
}

#[cfg(unix)]
fn write_bundle(kind: &str, result: &serde_json::Value) -> anyhow::Result<std::path::PathBuf> {
    let root = gobby_core::gobby_home()?.join("gcode-evidence-debug");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&root)?;
    let retention = Duration::from_secs(7 * 86400);
    for entry in std::fs::read_dir(&root)?.take(1000) {
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && entry.file_name().to_string_lossy().starts_with("bundle-")
            && entry.metadata()?.modified()?.elapsed().unwrap_or_default() > retention
        {
            std::fs::remove_dir_all(entry.path())?;
        }
    }
    let timestamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)?
        .as_nanos();
    let directory = root.join(format!("bundle-{timestamp}-{}", std::process::id()));
    std::fs::DirBuilder::new().mode(0o700).create(&directory)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(directory.join(format!("{kind}.json")))?;
    file.write_all(&serde_json::to_vec_pretty(result)?)?;
    file.sync_all()?;
    Ok(directory)
}
