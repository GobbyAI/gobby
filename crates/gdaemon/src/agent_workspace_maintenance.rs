//! Daemon-owned backups of persistent agent workspaces.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use gobby_core::daemon_git::{DaemonGit, GitOutcome, GitRequest};
use gobby_core::durable_file::durable_replace;
use tokio::fs;
use tokio::sync::{Mutex, MutexGuard};
use uuid::Uuid;

const GIT_TIMEOUT: Duration = Duration::from_secs(30);
const GC_TIMEOUT: Duration = Duration::from_secs(120);
const GC_INTERVAL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const INDEX_LOCK_AGE: Duration = Duration::from_secs(120);
const FILE_LIMIT: u64 = 1 << 20;
const PATHSPEC_CHUNK: usize = 200;
const BEGIN_EXCLUDES: &str = "# BEGIN GOBBY WORKSPACE EXCLUDES\n";
const END_EXCLUDES: &str = "\n# END GOBBY WORKSPACE EXCLUDES";
const SKIPPED_MARKER: &str = "# GOBBY SKIPPED ";
const SECRET_NAMES: &[&str] = &[
    ".secret_kek",
    "auth.json",
    "bootstrap.yaml",
    "local_cli_token",
];
const GENERATED_DIRECTORIES: &[&str] = &[
    ".git",
    ".codex",
    ".claude",
    ".droid",
    ".cache",
    ".venv",
    "venv",
    "node_modules",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".turbo",
    "target",
    "target-*",
    "build",
    "dist",
    "coverage",
    "gobby-pytest-home-*",
    "gobby-home",
];
const README: &str = "# Agent workspaces\n\n\
Daemon-written. Persistent definitions write `<definition>/current/`. On takeover, the\n\
previous owner's files move to `<definition>/history/session-<seq>/`; history is read-only\n\
recovery material. Other non-default definitions use `<definition>/session-<seq>/`, and\n\
teams share `epics/epic-<seq>/`. Default sessions use `default/session-<seq>/`.\n\
Only the nightly daemon backup commits this tree. Ownership journals live in the sibling\n\
daemon-only Git directory and are excluded from the backed-up tree. Agents do not run\n\
Git here, and retention deletes nothing.\n";

// The Cron owner schedules one job, and this also serializes manual and timed invocations.
static BACKUP_LOCK: Mutex<()> = Mutex::const_new(());

/// Maintain each project's sibling Git repository under the daemon's workspace root.
pub async fn run_workspace_cron(workspaces_root: &Path) -> Result<String> {
    let lock = Arc::new(BACKUP_LOCK.lock().await);
    let names = project_names(workspaces_root).await?;
    if names.is_empty() {
        return Ok("agent workspaces: 0 committed, 0 failed".to_owned());
    }
    let workspaces_root = fs::canonicalize(workspaces_root)
        .await
        .context("resolve workspace root")?;
    let mut committed = 0;
    let mut failed = 0;
    let mut invalid_names = 0;
    let git = backup_git();
    for name in names {
        let Some(name) = name.to_str() else {
            invalid_names += 1;
            continue;
        };
        let repo = WorkspaceRepo {
            git: &git,
            lock: &lock,
            anchor: workspaces_root.join(name),
            git_dir: workspaces_root.join(format!("{name}.git")),
        };
        let result = async {
            committed += usize::from(repo.backup(name).await?);
            repo.maybe_gc().await
        }
        .await;
        if result.is_err() {
            failed += 1;
        }
    }
    if invalid_names > 0 {
        tracing::warn!(
            count = invalid_names,
            "workspace project directory name is not UTF-8"
        );
    }
    if failed > 0 {
        tracing::warn!(count = failed, "agent workspace backup failed");
    }
    failed += invalid_names;
    Ok(format!(
        "agent workspaces: {committed} committed, {failed} failed"
    ))
}

fn backup_git() -> DaemonGit {
    let env = std::env::vars_os().filter(|(key, _)| !key.to_string_lossy().starts_with("GIT_"));
    DaemonGit::with_environment(
        env.chain(
            [
                ("GIT_CONFIG_GLOBAL", "/dev/null"),
                ("GIT_CONFIG_NOSYSTEM", "1"),
                ("GIT_AUTHOR_NAME", "Gobby Coordinator"),
                ("GIT_AUTHOR_EMAIL", "gobby-coordinator@localhost"),
                ("GIT_COMMITTER_NAME", "Gobby Coordinator"),
                ("GIT_COMMITTER_EMAIL", "gobby-coordinator@localhost"),
            ]
            .map(|(key, value)| (OsString::from(key), OsString::from(value))),
        ),
    )
}

async fn project_names(root: &Path) -> Result<BTreeSet<OsString>> {
    let mut names = BTreeSet::new();
    if !directory_present(root).await? {
        return Ok(names);
    }
    let mut entries = fs::read_dir(root).await.context("read workspace root")?;
    while let Some(entry) = entries.next_entry().await? {
        if entry.file_type().await?.is_dir() {
            let name = entry.file_name();
            let project = name
                .to_str()
                .and_then(|name| name.strip_suffix(".git"))
                .map(OsString::from);
            names.insert(project.unwrap_or(name));
        }
    }
    Ok(names)
}

fn valid_project(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
        && !name.to_ascii_lowercase().ends_with(".git")
        && Uuid::parse_str(name).is_err()
}

struct WorkspaceRepo<'a> {
    git: &'a DaemonGit,
    lock: &'a Arc<MutexGuard<'static, ()>>,
    anchor: PathBuf,
    git_dir: PathBuf,
}

impl WorkspaceRepo<'_> {
    async fn backup(&self, name: &str) -> Result<bool> {
        ensure!(
            valid_project(name),
            "invalid workspace project directory name"
        );
        self.initialize().await?;
        if !recover_index_lock(&self.git_dir.join("index.lock"), INDEX_LOCK_AGE).await? {
            return Ok(false);
        }
        let mut excludes = Exclusions::read(self).await?;
        excludes.refresh(self).await?;
        let tracked = self.git(["ls-files", "-z"], true).await?;
        let retired = nul_entries(&tracked).filter(|path| excluded_path(path));
        let retired: Vec<_> = retired.collect();
        self.change_index(
            &["rm", "--cached", "--force", "--ignore-unmatch", "--"],
            &retired,
        )
        .await?;

        let status = self.status(&excludes).await?;
        let mut eligible = Vec::new();
        for entry in nul_entries(&status) {
            let path = entry.get(3..).context("invalid Git status entry")?;
            ensure!(entry.get(2) == Some(&b' '), "invalid Git status entry");
            if excluded_path(path) {
                continue;
            }
            match inspect_path(&self.anchor, path).await? {
                PathState::Eligible => eligible.push(path),
                PathState::Skipped => {
                    if let Ok(path) = std::str::from_utf8(path) {
                        excludes.skipped.insert(path.to_owned());
                    }
                }
            }
        }
        excludes.save(self).await?;
        self.change_index(&["add", "-A", "--"], &eligible).await?;
        self.repair_staged().await?;
        let staged = self
            .git(["diff", "--cached", "--name-only", "-z"], true)
            .await?;
        if staged.is_empty() {
            return Ok(false);
        }
        let folders = nul_entries(&staged)
            .filter_map(|path| {
                path.iter()
                    .position(|&byte| byte == b'/')
                    .map(|end| &path[..end])
            })
            .map(String::from_utf8_lossy)
            .collect::<BTreeSet<_>>();
        let mut subject = String::from("agents-ws: timer");
        for name in folders {
            subject.push(' ');
            subject.push_str(&name);
        }
        self.git(["commit", "--no-gpg-sign", "--quiet", "-m", &subject], true)
            .await?;
        Ok(true)
    }

    async fn initialize(&self) -> Result<()> {
        if !directory_present(&self.anchor).await? {
            fs::create_dir(&self.anchor).await?;
        }
        directory_present(&self.git_dir).await?;
        if read_plain(&self.git_dir.join("HEAD")).await?.is_none() {
            self.git(["init", "--quiet", "-b", "main"], true).await?;
            self.git(["config", "core.bare", "false"], true).await?;
            let anchor = fs::canonicalize(&self.anchor).await?;
            self.git(
                [
                    OsStr::new("config"),
                    OsStr::new("core.worktree"),
                    anchor.as_os_str(),
                ],
                true,
            )
            .await?;
        }
        let readme = self.anchor.join("README.md");
        if read_plain(&readme).await?.as_deref() != Some(README) {
            self.replace_file(readme, README.to_owned(), 0o644).await?;
        }
        Ok(())
    }

    async fn status(&self, excludes: &Exclusions) -> Result<Vec<u8>> {
        let mut args: Vec<OsString> = [
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--no-renames",
            "--",
            ".",
        ]
        .map(OsString::from)
        .into();
        args.extend(
            excludes
                .skipped
                .iter()
                .filter(|path| !printable(path))
                .map(|path| OsString::from(format!(":(exclude,literal){path}"))),
        );
        self.git(args, false).await
    }

    async fn change_index(&self, command: &[&str], paths: &[&[u8]]) -> Result<()> {
        for chunk in paths.chunks(PATHSPEC_CHUNK) {
            let args = command.iter().copied().map(OsString::from).chain(
                chunk
                    .iter()
                    .map(|path| path_os_string(path))
                    .collect::<Result<Vec<_>>>()?,
            );
            self.git(args, true).await?;
        }
        Ok(())
    }

    async fn repair_staged(&self) -> Result<()> {
        let rejected = self.ineligible_staged().await?;
        if rejected.is_empty() {
            return Ok(());
        }
        let head = self
            .git
            .run(self.request(
                ["rev-parse", "--verify", "--quiet", "HEAD"],
                true,
                GIT_TIMEOUT,
            ))
            .await;
        let command: &[&str] = match head {
            GitOutcome::Exited { code: 1, .. } => {
                &["rm", "--cached", "--force", "--ignore-unmatch", "--"]
            }
            outcome => {
                git_output(outcome, "rev-parse")?;
                &["reset", "--quiet", "HEAD", "--"]
            }
        };
        let paths: Vec<_> = rejected.iter().map(Vec::as_slice).collect();
        self.change_index(command, &paths).await?;
        ensure!(
            self.ineligible_staged().await?.is_empty(),
            "ineligible files remain in the workspace index"
        );
        Ok(())
    }

    async fn ineligible_staged(&self) -> Result<Vec<Vec<u8>>> {
        // Check the actual index as a writer can race the working-tree inspection.
        let raw = self
            .git(
                [
                    "diff",
                    "--cached",
                    "--raw",
                    "--no-abbrev",
                    "--no-renames",
                    "-z",
                ],
                true,
            )
            .await?;
        let mut entries = nul_entries(&raw);
        let mut objects = Vec::new();
        let mut paths = Vec::new();
        let mut rejected = Vec::new();
        while let Some(header) = entries.next() {
            let path = entries.next().context("invalid staged workspace entry")?;
            let fields: Vec<_> = header.split(|&byte| byte == b' ').collect();
            ensure!(fields.len() == 5, "invalid staged workspace entry");
            if fields[4] == b"D" {
                continue;
            }
            if excluded_path(path) || !matches!(fields[1], b"100644" | b"100755") {
                rejected.push(path.to_vec());
                continue;
            }
            ensure!(
                !fields[3].is_empty() && fields[3].iter().all(u8::is_ascii_hexdigit),
                "invalid staged workspace object"
            );
            objects.extend_from_slice(fields[3]);
            objects.push(b'\n');
            paths.push(path);
        }
        if !objects.is_empty() {
            let request = self
                .request(
                    ["cat-file", "--batch-check=%(objecttype) %(objectsize)"],
                    true,
                    GIT_TIMEOUT,
                )
                .with_stdin(objects);
            let output = git_output(self.git.run(request).await, "cat-file")?;
            let output = std::str::from_utf8(&output)?;
            ensure!(
                output.lines().count() == paths.len(),
                "incomplete workspace object inspection"
            );
            for (line, path) in output.lines().zip(paths) {
                let size = line
                    .strip_prefix("blob ")
                    .context("invalid workspace index object")?
                    .parse::<u64>()?;
                if size > FILE_LIMIT {
                    rejected.push(path.to_vec());
                }
            }
        }
        Ok(rejected)
    }

    async fn maybe_gc(&self) -> Result<()> {
        let stamp = self.git_dir.join("gobby-gc-stamp");
        if let Some(metadata) = plain_metadata(&stamp).await?
            && metadata.modified()?.elapsed().unwrap_or_default() < GC_INTERVAL
        {
            return Ok(());
        }
        let request = self.request(["gc", "--auto", "--quiet"], true, GC_TIMEOUT);
        git_output(self.git.run(request).await, "gc")?;
        self.replace_file(stamp, String::new(), 0o600).await
    }

    async fn replace_file(&self, path: PathBuf, contents: String, mode: u32) -> Result<()> {
        // A blocking replacement can outlive the job's async timeout or stop signal.
        let lock = Arc::clone(self.lock);
        tokio::task::spawn_blocking(move || {
            let _lock = lock;
            durable_replace(&path, contents.as_bytes(), mode)
        })
        .await??;
        Ok(())
    }

    fn request(
        &self,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
        literal: bool,
        timeout: Duration,
    ) -> GitRequest {
        let mut flags = vec![
            OsString::from("--no-optional-locks"),
            OsString::from(if literal {
                "--literal-pathspecs"
            } else {
                "--no-literal-pathspecs"
            }),
            OsString::from("-c"),
            OsString::from("core.hooksPath=/dev/null"),
            OsString::from("-c"),
            OsString::from("core.fsmonitor=false"),
            OsString::from("--git-dir"),
            self.git_dir.as_os_str().to_owned(),
            OsString::from("--work-tree"),
            self.anchor.as_os_str().to_owned(),
        ];
        flags.extend(args.into_iter().map(|arg| arg.as_ref().to_owned()));
        GitRequest::new(&self.anchor, flags, timeout)
    }

    async fn git(
        &self,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
        literal: bool,
    ) -> Result<Vec<u8>> {
        let args: Vec<_> = args
            .into_iter()
            .map(|arg| arg.as_ref().to_owned())
            .collect();
        let command = args
            .first()
            .and_then(|arg| arg.to_str())
            .context("missing workspace Git command")?;
        let lock = self.git_dir.join("index.lock");
        let writing = matches!(command, "add" | "rm" | "reset" | "commit");
        let held = writing && entry_metadata(&lock).await?.is_some();
        let outcome = self
            .git
            .run(self.request(&args, literal, GIT_TIMEOUT))
            .await;
        if writing && !held && matches!(outcome, GitOutcome::TimedOut { .. }) {
            recover_index_lock(&lock, Duration::ZERO)
                .await
                .context("recover timed-out workspace index lock")?;
        }
        git_output(outcome, command)
    }
}

fn git_output(outcome: GitOutcome, command: &str) -> Result<Vec<u8>> {
    match outcome {
        GitOutcome::Exited {
            code: 0, stdout, ..
        } => Ok(stdout),
        GitOutcome::Exited { code, .. } => {
            bail!("workspace git {command} exited with status {code}")
        }
        GitOutcome::SpawnFailed(_) => bail!("could not start workspace git {command}"),
        GitOutcome::TimedOut { .. } => bail!("workspace git {command} timed out"),
    }
}

fn nul_entries(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split(|&byte| byte == 0)
        .filter(|entry| !entry.is_empty())
}

fn excluded_path(path: &[u8]) -> bool {
    let mut parts = path.rsplit(|&byte| byte == b'/');
    parts
        .next()
        .is_some_and(|name| SECRET_NAMES.iter().any(|secret| name == secret.as_bytes()))
        || parts.any(|part| {
            GENERATED_DIRECTORIES.iter().any(|pattern| {
                pattern.strip_suffix('*').map_or_else(
                    || part == pattern.as_bytes(),
                    |prefix| part.starts_with(prefix.as_bytes()),
                )
            })
        })
}

#[cfg(unix)]
fn path_os_string(path: &[u8]) -> Result<OsString> {
    use std::os::unix::ffi::OsStrExt;
    Ok(OsStr::from_bytes(path).to_owned())
}

#[cfg(not(unix))]
fn path_os_string(path: &[u8]) -> Result<OsString> {
    Ok(OsString::from(std::str::from_utf8(path)?))
}

#[derive(PartialEq, Eq)]
enum PathState {
    Eligible,
    Skipped,
}

async fn inspect_path(anchor: &Path, path: &[u8]) -> Result<PathState> {
    let path = path_os_string(path)?;
    let relative = Path::new(&path);
    let mut full = anchor.to_path_buf();
    let mut components = relative.components().peekable();
    ensure!(components.peek().is_some(), "empty workspace path");
    while let Some(component) = components.next() {
        let Component::Normal(part) = component else {
            bail!("invalid workspace path");
        };
        full.push(part);
        let Some(metadata) = entry_metadata(&full).await? else {
            return Ok(PathState::Eligible); // A previously tracked path can be deleted.
        };
        if components.peek().is_none() {
            return Ok(if metadata.is_file() && metadata.len() <= FILE_LIMIT {
                PathState::Eligible
            } else {
                PathState::Skipped
            });
        }
        if !metadata.is_dir() {
            return Ok(PathState::Skipped);
        }
    }
    Ok(PathState::Eligible)
}

struct Exclusions {
    original: String,
    skipped: BTreeSet<String>,
}

impl Exclusions {
    async fn read(repo: &WorkspaceRepo<'_>) -> Result<Self> {
        directory_present(&repo.git_dir.join("info")).await?;
        let original = read_plain(&repo.git_dir.join("info/exclude"))
            .await?
            .unwrap_or_default();
        let (_, block, _) = exclusion_parts(&original);
        let mut skipped = BTreeSet::new();
        for line in block.lines() {
            if let Some(pattern) = line.strip_prefix('/') {
                let mut chars = pattern.chars();
                let mut path = String::new();
                while let Some(ch) = chars.next() {
                    path.push(if ch == '\\' {
                        chars
                            .next()
                            .context("incomplete workspace exclusion escape")?
                    } else {
                        ch
                    });
                }
                skipped.insert(path);
            } else if let Some(value) = line.strip_prefix(SKIPPED_MARKER) {
                skipped.insert(serde_json::from_str(value)?);
            }
        }
        Ok(Self { original, skipped })
    }

    async fn refresh(&mut self, repo: &WorkspaceRepo<'_>) -> Result<()> {
        let mut retained = BTreeSet::new();
        for path in std::mem::take(&mut self.skipped) {
            if inspect_path(&repo.anchor, path.as_bytes()).await? == PathState::Skipped {
                retained.insert(path);
            }
        }
        self.skipped = retained;
        self.save(repo).await
    }

    async fn save(&self, repo: &WorkspaceRepo<'_>) -> Result<()> {
        let (prefix, _, suffix) = exclusion_parts(&self.original);
        let mut managed = format!("{}\n{BEGIN_EXCLUDES}", prefix.trim_end());
        for name in SECRET_NAMES {
            managed.push_str(name);
            managed.push('\n');
        }
        for name in GENERATED_DIRECTORIES {
            managed.push_str(name);
            managed.push_str("/\n");
        }
        for path in &self.skipped {
            if printable(path) {
                managed.push('/');
                for ch in path.chars() {
                    if "\\*?[] ".contains(ch) {
                        managed.push('\\');
                    }
                    managed.push(ch);
                }
            } else {
                managed.push_str(SKIPPED_MARKER);
                managed.push_str(&serde_json::to_string(path)?);
            }
            managed.push('\n');
        }
        managed.pop();
        managed.push_str(END_EXCLUDES);
        managed.push_str(suffix);
        if managed != self.original {
            let info = repo.git_dir.join("info");
            if !directory_present(&info).await? {
                fs::create_dir(&info).await?;
            }
            repo.replace_file(info.join("exclude"), managed, 0o600)
                .await?;
        }
        Ok(())
    }
}

fn exclusion_parts(text: &str) -> (&str, &str, &str) {
    if let Some((prefix, rest)) = text.split_once(BEGIN_EXCLUDES)
        && let Some((block, suffix)) = rest.split_once(END_EXCLUDES)
    {
        return (prefix, block, suffix);
    }
    (text, "", "\n")
}

fn printable(path: &str) -> bool {
    !path.chars().any(char::is_control)
}

async fn entry_metadata(path: &Path) -> std::io::Result<Option<std::fs::Metadata>> {
    match fs::symlink_metadata(path).await {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

async fn plain_metadata(path: &Path) -> Result<Option<std::fs::Metadata>> {
    let metadata = entry_metadata(path).await?;
    ensure!(
        metadata.as_ref().is_none_or(std::fs::Metadata::is_file),
        "workspace control path is not a regular file"
    );
    Ok(metadata)
}

async fn read_plain(path: &Path) -> Result<Option<String>> {
    if plain_metadata(path).await?.is_some() {
        return Ok(Some(fs::read_to_string(path).await?));
    }
    Ok(None)
}

async fn directory_present(path: &Path) -> Result<bool> {
    match entry_metadata(path).await? {
        Some(metadata) if metadata.is_dir() => Ok(true),
        Some(_) => bail!("workspace path is not a directory"),
        None => Ok(false),
    }
}

#[cfg(unix)]
async fn recover_index_lock(path: &Path, minimum_age: Duration) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;

    let Some(before) = entry_metadata(path).await? else {
        return Ok(true);
    };
    if !before.is_file() || before.modified()?.elapsed().unwrap_or_default() < minimum_age {
        return Ok(false);
    }
    let output = tokio::time::timeout(
        GIT_TIMEOUT,
        tokio::process::Command::new("lsof")
            .args(["-w", "-t", "--"])
            .arg(path)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("workspace index lock inspection timed out")??;
    ensure!(
        matches!(output.status.code(), Some(0 | 1)) && output.stderr.is_empty(),
        "could not inspect workspace index lock holder"
    );
    let Some(after) = entry_metadata(path).await? else {
        return Ok(true);
    };
    if (before.dev(), before.ino(), before.modified()?)
        != (after.dev(), after.ino(), after.modified()?)
        || output.status.code() != Some(1)
        || !output.stdout.is_empty()
    {
        return Ok(false);
    }
    match fs::remove_file(path).await {
        Ok(()) => tracing::warn!("recovered unheld workspace index lock"),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(true)
}

#[cfg(not(unix))]
async fn recover_index_lock(path: &Path, _minimum_age: Duration) -> Result<bool> {
    Ok(entry_metadata(path).await?.is_none())
}
