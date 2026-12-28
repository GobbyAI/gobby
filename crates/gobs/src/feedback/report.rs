use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::Local;
use gobby_core::postgres_pool::{FenceCapture, Pool};

use super::{FeedbackError, store::Run};

const COMPONENTS: &[&str] = &[".gobby", "reports", "feedback"];
const MARKER: &str = "<!-- gobby-feedback-outcomes -->";

fn directories(dry_run: bool) -> impl Iterator<Item = &'static str> {
    COMPONENTS
        .iter()
        .copied()
        .chain(dry_run.then_some("dry-run"))
}

pub(super) fn destination(root: &Path, run: &Run) -> PathBuf {
    let mut path = root.to_owned();
    path.extend(directories(run.dry_run));
    path.push(format!(
        "gobby-feedback-{}.md",
        run.created_at.with_timezone(&Local).format("%Y%m%d")
    ));
    path
}

pub(super) fn combine(summary: &str, digest: &str) -> String {
    let summary = summary.split(MARKER).next().unwrap_or_default().trim_end();
    if summary.is_empty() {
        return digest.to_owned();
    }
    let ledger = digest.replacen(
        "# Session-feedback review digest",
        "## Review evidence and outcomes",
        1,
    );
    format!("{summary}\n\n{MARKER}\n\n{ledger}")
}

/// The caller holds the database fence for this transaction. The capture guard also
/// holds the pool's in-process binding through the external publication effect.
pub(super) async fn publish(
    pool: Arc<Pool>,
    capture: FenceCapture,
    root: PathBuf,
    path: &Path,
    dry_run: bool,
    markdown: &str,
) -> Result<(), FeedbackError> {
    let name = path
        .file_name()
        .ok_or_else(|| FeedbackError::Invalid("missing report filename".into()))?
        .to_owned();
    let content = format!("{}\n", markdown.trim_end());
    tokio::task::spawn_blocking(move || {
        capture
            .with_current_binding(&pool, || write(&root, &name, dry_run, content.as_bytes()))?
            .map_err(FeedbackError::from)
    })
    .await?
}

#[cfg(unix)]
fn write(
    root: &Path,
    name: &std::ffi::OsStr,
    dry_run: bool,
    content: &[u8],
) -> std::io::Result<()> {
    use std::fs::File;
    use std::io::{Error, Write};

    use rustix::fs::{Mode, OFlags, fstat, openat, renameat, unlinkat};

    let parent = open_directory(root, dry_run, true)?;
    require_regular_or_absent(&parent, name)?;
    let temporary = format!(".feedback-{}.tmp", uuid::Uuid::new_v4());
    let fd = openat(
        &parent,
        &temporary,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?;
    let result = (|| {
        let mut file = File::from(fd);
        file.write_all(content)?;
        file.sync_all()?;
        drop(file);
        let live = open_directory(root, dry_run, false)?;
        let held_stat = fstat(&parent)?;
        let live_stat = fstat(&live)?;
        if (held_stat.st_dev, held_stat.st_ino) != (live_stat.st_dev, live_stat.st_ino) {
            return Err(Error::other(
                "feedback report directory changed during publication",
            ));
        }
        require_regular_or_absent(&parent, name)?;
        renameat(&parent, &temporary, &parent, name)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = unlinkat(&parent, &temporary, rustix::fs::AtFlags::empty());
    }
    result
}

#[cfg(unix)]
fn open_directory(
    root: &Path,
    dry_run: bool,
    create: bool,
) -> std::io::Result<rustix::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags, mkdirat, open, openat};
    use rustix::io::Errno;

    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut directory = open(root, flags, Mode::empty())?;
    for name in directories(dry_run) {
        directory = match openat(&directory, name, flags, Mode::empty()) {
            Err(Errno::NOENT) if create => {
                match mkdirat(&directory, name, Mode::RUSR | Mode::WUSR | Mode::XUSR) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(error) => return Err(error.into()),
                }
                openat(&directory, name, flags, Mode::empty())?
            }
            opened => opened?,
        };
    }
    Ok(directory)
}

#[cfg(unix)]
fn require_regular_or_absent(
    parent: &rustix::fd::OwnedFd,
    name: &std::ffi::OsStr,
) -> std::io::Result<()> {
    use rustix::fs::{AtFlags, FileType, statat};
    use rustix::io::Errno;

    match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if FileType::from_raw_mode(stat.st_mode).is_file() => Ok(()),
        Err(Errno::NOENT) => Ok(()),
        Err(error) => Err(error.into()),
        Ok(_) => Err(std::io::Error::other(
            "feedback report destination is not a regular file",
        )),
    }
}

#[cfg(not(unix))]
fn write(
    _root: &Path,
    _name: &std::ffi::OsStr,
    _dry_run: bool,
    _content: &[u8],
) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "descriptor-relative feedback reports are unavailable",
    ))
}
