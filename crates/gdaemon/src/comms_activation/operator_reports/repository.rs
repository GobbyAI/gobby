use std::ffi::OsString;
use std::path::Path;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, ensure};
use chrono::DateTime;
use gobby_core::git_child::{GitExit, GitOutput, run_git_without_fetching};

const GIT_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) struct WorktreeMetrics {
    pub behind: u64,
    pub ahead: u64,
    pub dirty: usize,
    pub last_commit: SystemTime,
    pub changed_at: SystemTime,
}

pub(super) fn is_object_name(sha: &str) -> bool {
    (4..=64).contains(&sha.len())
        && sha
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub(super) fn on_branch(root: &Path, sha: &str, branch: &str) -> Result<bool> {
    ensure!(is_object_name(sha), "invalid landing object name");
    let commit = rev(root, sha)?;
    let head = rev(root, branch)?;
    match git(root, &["merge-base", "--is-ancestor", &commit, &head])?.status {
        GitExit::Code(0) => Ok(true),
        GitExit::Code(1) => Ok(false),
        _ => anyhow::bail!("Git ancestry check failed"),
    }
}

pub(super) fn metrics(root: &Path, base: &str) -> Result<WorktreeMetrics> {
    let base = rev(root, base)?;
    let count = text(
        root,
        &[
            "rev-list",
            "--left-right",
            "--count",
            &format!("{base}...HEAD"),
        ],
    )?;
    let mut counts = count.split_whitespace();
    let behind = counts.next().context("missing Git behind count")?.parse()?;
    let ahead = counts.next().context("missing Git ahead count")?.parse()?;
    let status = text(
        root,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )?;
    let mut entries = status.split_terminator('\0');
    let mut dirty = 0;
    let mut staged = false;
    let last_commit =
        DateTime::parse_from_rfc3339(text(root, &["log", "-1", "--format=%cI"])?.trim())?;
    let last_commit: SystemTime = last_commit.into();
    let mut changed_at = last_commit;
    while let Some(entry) = entries.next() {
        let flag = entry.get(..2).context("invalid Git status record")?;
        let path = entry.get(3..).context("missing Git status path")?;
        dirty += 1;
        staged |= !matches!(flag.as_bytes()[0], b' ' | b'?');
        changed_at = changed_at.max(changed(root, path)?);
        if flag.contains('R') || flag.contains('C') {
            let source = entries.next().context("missing Git rename source")?;
            changed_at = changed_at.max(changed(root, source)?);
        }
    }
    if staged {
        let index = text(root, &["rev-parse", "--git-path", "index"])?;
        changed_at = changed_at.max(changed(root, index.trim())?);
    }
    Ok(WorktreeMetrics {
        behind,
        ahead,
        dirty,
        last_commit,
        changed_at,
    })
}

fn changed(root: &Path, path: &str) -> Result<SystemTime> {
    let mut path = root.join(path);
    loop {
        match path.symlink_metadata() {
            Ok(meta) => {
                let time = meta.modified()?;
                #[cfg(unix)]
                let time = {
                    use std::os::unix::fs::MetadataExt;
                    DateTime::<chrono::Utc>::from_timestamp(
                        meta.ctime(),
                        meta.ctime_nsec().try_into()?,
                    )
                    .map_or(time, |ctime| time.max(ctime.into()))
                };
                return Ok(time);
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                ensure!(path.pop(), "Git change has no surviving ancestor");
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn rev(root: &Path, name: &str) -> Result<String> {
    let sha = text(
        root,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{name}^{{commit}}"),
        ],
    )?;
    let sha = sha.trim();
    ensure!(is_object_name(sha), "invalid Git revision");
    Ok(sha.to_owned())
}

fn text(root: &Path, args: &[&str]) -> Result<String> {
    let output = git(root, args)?;
    ensure!(output.status == GitExit::Code(0), "Git status read failed");
    Ok(String::from_utf8(output.stdout)?)
}

fn git(root: &Path, args: &[&str]) -> Result<GitOutput> {
    ensure!(root.is_absolute(), "Git checkout must be absolute");
    let args: Vec<OsString> = std::iter::once("--no-optional-locks")
        .chain(args.iter().copied())
        .map(OsString::from)
        .collect();
    Ok(run_git_without_fetching(root, &args, None, GIT_TIMEOUT)?)
}
