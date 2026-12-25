//! Live Git runs are anchored to the observed checkout, including across awaits.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use gobby_core::checkout_paths::Target;
use gobby_core::git_checkout::{CheckoutIdentity, clean_git};
use gobby_core::git_child::{GitExit, GitOutput, run_git_in_held_directory_capped};
use gobby_core::held_directory;
use gobby_core::project_metadata::{self, MetadataGuard};
use serde_json::{Value, json};

use super::GitVerificationError as Error;

const OUTPUT_MAX: u64 = 8 * 1024 * 1024;
const FILE_MAX: u64 = 1024 * 1024;
pub(super) const TIMEOUT: Duration = Duration::from_secs(120);

pub(super) struct Repository {
    root: OwnedFd,
    identity: CheckoutIdentity,
    metadata: Option<MetadataGuard>,
    pub(super) git_dir: PathBuf,
    deadline: Instant,
}

fn refused<T>() -> Result<T, Error> {
    Err(Error::RefusedCheckout)
}

impl Repository {
    pub(super) async fn open(root: &Path, timeout: Duration) -> Result<Self, Error> {
        let mut repo = Self::acquire(root, timeout).await?;
        repo.git_dir = repo.verify().await?;
        Ok(repo)
    }

    pub(super) async fn acquire(root: &Path, timeout: Duration) -> Result<Self, Error> {
        let path = root.to_owned();
        tokio::task::spawn_blocking(move || Self::hold(&path, timeout))
            .await
            .map_err(|_| Error::RefusedCheckout)?
    }

    pub(super) async fn verify(&self) -> Result<PathBuf, Error> {
        self.config().await?;
        let top = self.text(&["rev-parse", "--show-toplevel"]).await?;
        if Path::new(&top) != self.identity.root_path() {
            return refused();
        }
        let dir = self.text(&["rev-parse", "--absolute-git-dir"]).await?;
        let dir = PathBuf::from(dir);
        let info = dir.metadata().map_err(|_| Error::RefusedCheckout)?;
        if !dir.is_absolute() || self.identity.directory_ids()[2] != (info.dev(), info.ino()) {
            return refused();
        }
        self.check_attrs(None).await?;
        Ok(dir)
    }

    fn hold(root: &Path, timeout: Duration) -> Result<Self, Error> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(Error::ExecutionUnavailable)?;
        let canonical = root.canonicalize().map_err(|_| Error::RefusedCheckout)?;
        if !root.is_absolute() || canonical != root {
            return refused();
        }
        let root = canonical;
        let held = held_directory::open(&root).map_err(|_| Error::RefusedCheckout)?;
        let identity =
            CheckoutIdentity::observe(&root, &held).map_err(|_| Error::RefusedCheckout)?;
        let metadata = match root.join(".gobby").symlink_metadata() {
            Ok(_) => {
                let guard = project_metadata::lock(
                    &root,
                    deadline.saturating_duration_since(Instant::now()),
                )
                .map_err(Error::Metadata)?;
                guard.read().map_err(Error::Metadata)?;
                Some(guard)
            }
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => {
                return Err(Error::Metadata(
                    project_metadata::MetadataRefusal::Unreadable(error.kind()),
                ));
            }
        };
        Ok(Self {
            root: held.into(),
            identity,
            metadata,
            git_dir: PathBuf::new(),
            deadline,
        })
    }

    pub(super) fn identity(&self) -> Value {
        json!(self.identity.directory_ids())
    }

    pub(super) fn root(&self) -> &Path {
        self.identity.root_path()
    }

    pub(super) fn current(&self) -> Result<(), Error> {
        if !self.identity.is_current() {
            return refused();
        }
        if let Some(guard) = &self.metadata {
            let held = File::from(self.root.try_clone().map_err(|_| Error::RefusedCheckout)?);
            if !guard.is_current_in(&held).map_err(Error::Metadata)? {
                return refused();
            }
            guard.read().map_err(Error::Metadata)?;
        } else if !matches!(self.root().join(".gobby").symlink_metadata(), Err(e) if e.kind() == ErrorKind::NotFound)
        {
            return refused();
        }
        Ok(())
    }

    pub(super) async fn run(&self, args: &[&str]) -> Result<GitOutput, Error> {
        self.run_with_env(args, &[]).await
    }

    async fn run_with_env(
        &self,
        args: &[&str],
        env: &[(&str, &OsStr)],
    ) -> Result<GitOutput, Error> {
        self.current()?;
        let mut command = clean_git();
        command
            .envs(env.iter().copied())
            .env("LC_ALL", "C")
            .env("GIT_EDITOR", "false")
            .args([
                "-c",
                "core.untrackedCache=false",
                "-c",
                "core.splitIndex=false",
                "-c",
                "core.sparseCheckout=false",
                "-c",
                "core.protectHFS=true",
                "-c",
                "core.protectNTFS=true",
                "-c",
                "commit.gpgSign=false",
                "-c",
                "merge.autoStash=false",
                "-c",
                "rerere.enabled=false",
                "-c",
                "submodule.recurse=false",
                "-c",
                "gc.auto=0",
                "-c",
                "maintenance.auto=false",
                "-c",
                "protocol.allow=never",
            ])
            .args(args);
        let output = run_git_in_held_directory_capped(
            &self.root,
            command,
            self.deadline.saturating_duration_since(Instant::now()),
            OUTPUT_MAX,
        )
        .await
        .map_err(|_| Error::ExecutionUnavailable)?;
        self.current()?;
        Ok(GitOutput {
            status: output
                .status
                .code()
                .map_or(GitExit::Signaled, GitExit::Code),
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }

    pub(super) async fn merge_tree(&self, a: &str, b: &str) -> Result<GitOutput, Error> {
        self.preflight(a).await?;
        self.check_attrs(Some(b)).await?;
        let objects = self
            .text(&[
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "objects",
            ])
            .await?;
        let objects = Path::new(&objects);
        if !objects.is_absolute() || objects.as_os_str().as_encoded_bytes().contains(&b':') {
            return refused();
        }
        // Use the real merge algorithm while keeping its temporary objects out
        // of the caller's repository.
        let scratch = tempfile::tempdir().map_err(|_| Error::ExecutionUnavailable)?;
        self.run_with_env(
            &[
                "merge-tree",
                "--write-tree",
                "--name-only",
                "--no-messages",
                "-z",
                a,
                b,
            ],
            &[
                ("GIT_OBJECT_DIRECTORY", scratch.path().as_os_str()),
                ("GIT_ALTERNATE_OBJECT_DIRECTORIES", objects.as_os_str()),
            ],
        )
        .await
    }

    pub(super) async fn probe_local_origin(
        &self,
        origin: &Path,
        branch: &str,
    ) -> Result<Option<bool>, Error> {
        let Ok(path) = origin.canonicalize() else {
            return Ok(None);
        };
        if !origin.is_absolute()
            || path != origin
            || !path.join("objects").is_dir()
            || !path.join("HEAD").is_file()
            || path.join(".git").symlink_metadata().is_ok()
            || path.to_str().is_none_or(|p| p.contains([':', '\n', '\r']))
        {
            return Ok(None);
        }
        let reference = format!("refs/heads/{branch}");
        self.text(&["check-ref-format", &reference]).await?;
        self.config().await?;
        let output = self
            .run_with_env(
                &[
                    "push",
                    "--dry-run",
                    "--no-verify",
                    "--porcelain",
                    "--",
                    path.to_str().ok_or(Error::RefusedCheckout)?,
                    &format!("HEAD:{reference}"),
                ],
                &[("GIT_ALLOW_PROTOCOL", OsStr::new("file"))],
            )
            .await?;
        Ok(match output.status {
            GitExit::Code(0) => Some(false),
            GitExit::Code(1) if output.stdout.starts_with(b"To ") => {
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .any(|line| line.starts_with("!\t") && line.contains("[rejected]"))
                    .then_some(true)
            }
            _ => None,
        })
    }

    pub(super) async fn text(&self, args: &[&str]) -> Result<String, Error> {
        stdout(self.run(args).await?)
    }

    pub(super) async fn config(&self) -> Result<(), Error> {
        let raw = self
            .text(&["config", "--null", "--list", "--no-includes"])
            .await?;
        for record in raw.split_terminator('\0') {
            let (key, value) = record.split_once('\n').unwrap_or((record, ""));
            let key = key.to_ascii_lowercase();
            let allowed = matches!(
                key.as_str(),
                "core.repositoryformatversion"
                    | "core.filemode"
                    | "core.bare"
                    | "core.logallrefupdates"
                    | "core.ignorecase"
                    | "core.precomposeunicode"
                    | "core.autocrlf"
                    | "core.safecrlf"
                    | "core.eol"
                    | "core.symlinks"
                    | "user.name"
                    | "user.email"
                    | "user.useconfigonly"
                    | "commit.gpgsign"
                    | "extensions.objectformat"
                    | "extensions.refstorage"
                    | "init.defaultbranch"
                    | "pull.rebase"
                    | "pull.ff"
                    | "push.default"
                    | "core.hookspath"
                    | "core.fsmonitor"
                    | "core.attributesfile"
                    | "core.usereplacerefs"
                    | "core.untrackedcache"
                    | "core.splitindex"
                    | "core.sparsecheckout"
                    | "core.protecthfs"
                    | "core.protectntfs"
                    | "merge.autostash"
                    | "rerere.enabled"
                    | "submodule.recurse"
                    | "gc.auto"
                    | "maintenance.auto"
                    | "protocol.allow"
            ) || (key.starts_with("branch.")
                && (key.ends_with(".remote") || key.ends_with(".merge")))
                || (key.starts_with("remote.")
                    && (key.ends_with(".url") || key.ends_with(".fetch")));
            if !allowed
                || value.contains(['\n', '\r'])
                || (matches!(key.as_str(), "core.hookspath" | "core.attributesfile")
                    && value != "/dev/null")
                || (matches!(
                    key.as_str(),
                    "core.fsmonitor"
                        | "core.usereplacerefs"
                        | "core.untrackedcache"
                        | "core.splitindex"
                        | "core.sparsecheckout"
                        | "merge.autostash"
                        | "rerere.enabled"
                        | "submodule.recurse"
                        | "maintenance.auto"
                ) && value != "false")
                || (key == "protocol.allow" && value != "never")
                || (matches!(key.as_str(), "core.protecthfs" | "core.protectntfs")
                    && value != "true")
            {
                return Err(Error::ExecutionUnavailable);
            }
        }
        Ok(())
    }

    pub(super) async fn check_attrs(&self, target: Option<&str>) -> Result<(), Error> {
        let paths = if let Some(target) = target {
            self.text(&["ls-tree", "-r", "-z", target]).await?
        } else {
            self.text(&["ls-files", "--stage", "-z"]).await?
        };
        let mut names = Vec::new();
        for line in paths.split_terminator('\0') {
            let (mode, name) = line.split_once('\t').ok_or(Error::RefusedCheckout)?;
            if !mode.starts_with("100") || !safe_git_path(name) {
                return refused();
            }
            if name.ends_with(".gitattributes") {
                let data = if let Some(target) = target {
                    self.text(&["show", &format!("{target}:{name}")]).await?
                } else {
                    self.read_file(name).await?
                };
                if data
                    .lines()
                    .filter(|line| !line.trim_start().starts_with('#'))
                    .flat_map(str::split_whitespace)
                    .any(|token| {
                        token.starts_with("filter=")
                            || token.starts_with("merge=")
                            || token.starts_with("diff=")
                            || token.starts_with("working-tree-encoding=")
                    })
                {
                    return Err(Error::ExecutionUnavailable);
                }
            }
            names.push(name);
        }
        for batch in names.chunks(64) {
            let mut args = vec![
                "check-attr",
                "-z",
                "filter",
                "diff",
                "merge",
                "working-tree-encoding",
                "--",
            ];
            args.extend_from_slice(batch);
            let attrs = self.text(&args).await?;
            let fields = attrs.split_terminator('\0').collect::<Vec<_>>();
            if fields.len() != batch.len() * 12
                || fields
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .any(|a| !matches!(a[2], "unspecified" | "set" | "unset"))
            {
                return Err(Error::ExecutionUnavailable);
            }
        }
        Ok(())
    }

    pub(super) async fn read_file(&self, name: &str) -> Result<String, Error> {
        if !safe_path(name) {
            return refused();
        }
        let target =
            Target::below(&self.root, Path::new(name)).map_err(|_| Error::RefusedCheckout)?;
        tokio::task::spawn_blocking(move || {
            let file = target.open_file().map_err(|_| Error::RefusedCheckout)?;
            let metadata = file.metadata().map_err(|_| Error::RefusedCheckout)?;
            if !metadata.is_file() || metadata.nlink() != 1 || metadata.len() > FILE_MAX {
                return refused();
            }
            let mut text = String::new();
            file.take(FILE_MAX + 1)
                .read_to_string(&mut text)
                .map_err(|_| Error::RefusedCheckout)?;
            if text.len() as u64 > FILE_MAX || text.contains('\0') {
                return refused();
            }
            Ok(text)
        })
        .await
        .map_err(|_| Error::RefusedCheckout)?
    }

    pub(super) async fn replace_conflict(
        &self,
        path: &str,
        original: &str,
        contents: &str,
    ) -> Result<(), Error> {
        if !safe_path(path) || contents.len() as u64 > FILE_MAX || contents.contains('\0') {
            return refused();
        }
        let target =
            Target::below(&self.root, Path::new(path)).map_err(|_| Error::RefusedCheckout)?;
        let expected = original.to_owned();
        let contents = contents.to_owned();
        tokio::task::spawn_blocking(move || {
            use std::io::Write;
            let mut file = target
                .file()
                .and_then(|entry| entry.open_for_update())
                .map_err(|_| Error::RefusedCheckout)?;
            let metadata = file.metadata().map_err(|_| Error::RefusedCheckout)?;
            if !metadata.is_file()
                || metadata.nlink() != 1
                || metadata.len() != expected.len() as u64
            {
                return refused();
            }
            let mut actual = String::new();
            file.read_to_string(&mut actual)
                .map_err(|_| Error::RefusedCheckout)?;
            if actual != expected {
                return refused();
            }
            file.set_len(0).map_err(|_| Error::ExecutionUnavailable)?;
            std::io::Seek::rewind(&mut file).map_err(|_| Error::ExecutionUnavailable)?;
            file.write_all(contents.as_bytes())
                .map_err(|_| Error::ExecutionUnavailable)?;
            file.sync_all().map_err(|_| Error::ExecutionUnavailable)
        })
        .await
        .map_err(|_| Error::RefusedCheckout)?
    }

    pub(super) async fn marker(&self, name: &'static str) -> Result<bool, Error> {
        let path = self.git_dir.join(name);
        tokio::task::spawn_blocking(move || match path.symlink_metadata() {
            Ok(meta)
                if !meta.is_symlink()
                    && (meta.is_dir() || (meta.is_file() && meta.nlink() == 1)) =>
            {
                Ok(true)
            }
            Ok(_) => refused(),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(_) => refused(),
        })
        .await
        .map_err(|_| Error::RefusedCheckout)?
    }

    pub(super) async fn oid(&self, reference: &str) -> Result<String, Error> {
        let oid = self
            .text(&["rev-parse", "--verify", "--end-of-options", reference])
            .await?;
        if !matches!(oid.len(), 40 | 64) || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
            return refused();
        }
        Ok(oid)
    }

    pub(super) async fn branch(&self) -> Result<String, Error> {
        let branch = self.text(&["symbolic-ref", "HEAD"]).await?;
        branch
            .strip_prefix("refs/heads/")
            .map(str::to_owned)
            .ok_or(Error::RefusedCheckout)
    }

    pub(super) async fn index(&self) -> Result<String, Error> {
        if !self.marker("index").await? {
            return refused();
        }
        let path = self.git_dir.join("index");
        let path = path.to_str().ok_or(Error::RefusedCheckout)?;
        self.text(&["hash-object", "--no-filters", "--", path])
            .await
    }

    pub(super) async fn conflict_paths(&self) -> Result<Vec<String>, Error> {
        let paths = self
            .text(&[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--name-only",
                "--diff-filter=U",
                "-z",
            ])
            .await?;
        paths
            .split_terminator('\0')
            .map(|name| {
                if safe_path(name) {
                    Ok(name.to_owned())
                } else {
                    refused()
                }
            })
            .collect()
    }

    pub(super) async fn preflight(&self, target: &str) -> Result<(), Error> {
        self.config().await?;
        self.check_attrs(None).await?;
        self.check_attrs(Some(target)).await?;
        let changed = self
            .text(&[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-renames",
                "--name-only",
                "-z",
                "HEAD",
                target,
            ])
            .await?;
        if changed.split_terminator('\0').any(|path| !safe_path(path)) {
            return refused();
        }
        Ok(())
    }

    pub(super) async fn merge_identity(&self, head: &str, target: &str) -> Result<(), Error> {
        if !self.marker("MERGE_HEAD").await?
            || !self.marker("ORIG_HEAD").await?
            || self.oid("ORIG_HEAD").await? != head
            || self.oid("MERGE_HEAD").await? != target
        {
            return refused();
        }
        for marker in [
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "rebase-merge",
            "rebase-apply",
            "sequencer",
            "index.lock",
        ] {
            if self.marker(marker).await? {
                return refused();
            }
        }
        Ok(())
    }

    pub(super) async fn target(&self, name: &str) -> Result<String, Error> {
        if name.is_empty() || name.starts_with('-') || name.contains(['\0', '\n', '\r']) {
            return refused();
        }
        if matches!(name.len(), 40 | 64) && name.bytes().all(|b| b.is_ascii_hexdigit()) {
            let oid = self.oid(&format!("{name}^{{commit}}")).await?;
            if oid != name {
                return refused();
            }
            return Ok(oid);
        }
        let reference = if let Some(branch) = name.strip_prefix("origin/") {
            format!("refs/remotes/origin/{branch}")
        } else {
            format!("refs/heads/{name}")
        };
        self.text(&["check-ref-format", &reference]).await?;
        self.oid(&format!("{reference}^{{commit}}")).await
    }

    pub(super) async fn status(&self) -> Result<Vec<String>, Error> {
        // PostgreSQL jsonb cannot store Git's NUL separators in strings.
        let records = self
            .text(&["status", "--porcelain=v1", "-z", "--untracked-files=all"])
            .await?;
        Ok(records.split_terminator('\0').map(str::to_owned).collect())
    }

    pub(super) async fn idle(&self) -> Result<(), Error> {
        for marker in [
            "MERGE_HEAD",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "rebase-merge",
            "rebase-apply",
            "sequencer",
            "index.lock",
        ] {
            if self.marker(marker).await? {
                return refused();
            }
        }
        if !self.status().await?.is_empty() {
            return refused();
        }
        Ok(())
    }
}

/// The output of a command that must have succeeded, without its last line ending.
pub(super) fn stdout(output: GitOutput) -> Result<String, Error> {
    if output.status != GitExit::Code(0) {
        return Err(Error::ExecutionUnavailable);
    }
    let text = String::from_utf8(output.stdout).map_err(|_| Error::ExecutionUnavailable)?;
    Ok(text.strip_suffix('\n').unwrap_or(&text).to_owned())
}

pub(super) fn safe_path(name: &str) -> bool {
    if !safe_git_path(name) {
        return false;
    }
    let mut parts = name.split('/');
    if !parts
        .next()
        .is_some_and(|part| part.eq_ignore_ascii_case(".gobby"))
    {
        return true;
    }
    parts.next().is_some_and(|part| {
        let part = part.to_ascii_lowercase();
        part != "project.json"
            && !part.starts_with(".project.json.")
            && part != ".project-update-recovery"
    })
}

fn safe_git_path(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(['\0', '\r', '\n', '\\', '\t'])
        && !name
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
        && Path::new(name).components().all(|part| {
            matches!(part, Component::Normal(n) if
            !n.eq_ignore_ascii_case(".git"))
        })
}
