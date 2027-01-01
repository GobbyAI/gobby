//! Live Git runs are anchored to the observed checkout, including across awaits.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use gobby_core::checkout_paths::Target;
use gobby_core::git_checkout::{CheckoutIdentity, clean_git};
use gobby_core::git_child::{
    GitExit, GitOutput, configure_git_in_held_directory, run_git_in_held_directory_capped,
};
use gobby_core::held_directory;
use gobby_core::project_metadata::{self, MetadataGuard};
use serde_json::{Value, json};
use tokio::process::Command;

use super::GitVerificationError as Error;

/// The daemon's limit for reading a checkout, `OUTPUT_MAX` in `checkout_read.rs`.
const OUTPUT_MAX: u64 = 8 * 1024 * 1024;
/// The daemon's limit for one file, `FILE_MAX` in `checkout_create_effects.rs`.
pub(super) const FILE_MAX: u64 = 1024 * 1024;
/// The Python merge resolver's limit for one Git merge, in `worktrees/merge/resolver.py`.
pub(super) const TIMEOUT: Duration = Duration::from_secs(120);
/// The mode Git gives a tracked symbolic link.
const LINK: &str = "120000 ";
/// Names one `git check-attr` process gets.
const ATTR_BATCH: usize = 1024;
/// Bytes those names may take as arguments. The smallest limit of a supported host is 1 MiB, on
/// macOS, for all arguments and the environment; everything beside the names is a few KiB.
const ATTR_BATCH_BYTES: usize = 256 * 1024;

/// What every child runs with, whatever the repository sets. The guard reads the same table.
const FIXED: [(&str, &str); 16] = [
    ("core.hooksPath", "/dev/null"),
    ("core.fsmonitor", "false"),
    ("core.attributesFile", "/dev/null"),
    ("core.useReplaceRefs", "false"),
    ("core.untrackedCache", "false"),
    ("core.splitIndex", "false"),
    ("core.sparseCheckout", "false"),
    ("core.protectHFS", "true"),
    ("core.protectNTFS", "true"),
    ("commit.gpgSign", "false"),
    ("merge.autoStash", "false"),
    ("rerere.enabled", "false"),
    ("submodule.recurse", "false"),
    ("gc.auto", "0"),
    ("maintenance.auto", "false"),
    ("protocol.allow", "never"),
];

pub(super) struct Repository {
    root: OwnedFd,
    identity: CheckoutIdentity,
    metadata: Option<MetadataGuard>,
    pub(super) git_dir: PathBuf,
    deadline: Mutex<Instant>,
    merge_attributes: bool,
}

fn refused<T>() -> Result<T, Error> {
    Err(Error::RefusedCheckout)
}

impl Repository {
    pub(super) async fn open(root: &Path, timeout: Duration) -> Result<Self, Error> {
        Self::open_with_attributes(root, timeout, false).await
    }

    pub(super) async fn open_landing(root: &Path, timeout: Duration) -> Result<Self, Error> {
        Self::open_with_attributes(root, timeout, true).await
    }

    async fn open_with_attributes(
        root: &Path,
        timeout: Duration,
        merge: bool,
    ) -> Result<Self, Error> {
        let mut repo = Self::acquire(root, timeout).await?;
        repo.merge_attributes = merge;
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
            deadline: Mutex::new(deadline),
            merge_attributes: false,
        })
    }

    pub(super) fn identity(&self) -> Value {
        json!(self.identity.directory_ids())
    }

    pub(super) fn root(&self) -> &Path {
        self.identity.root_path()
    }

    pub(super) fn into_verification_directory(self) -> Result<(OwnedFd, CheckoutIdentity), Error> {
        self.current()?;
        Ok((self.root, self.identity))
    }

    pub(super) fn owns_repository_of(&self, other: &Self) -> bool {
        self.identity.owns_common_directory_of(&other.identity)
    }

    pub(super) async fn common_directory(&self) -> Result<File, Error> {
        let directory = self
            .text(&["rev-parse", "--path-format=absolute", "--git-common-dir"])
            .await?;
        let held =
            held_directory::open(Path::new(&directory)).map_err(|_| Error::RefusedCheckout)?;
        let meta = held.metadata().map_err(|_| Error::RefusedCheckout)?;
        if self.identity.directory_ids()[3] != (meta.dev(), meta.ino()) {
            return refused();
        }
        Ok(held)
    }

    pub(super) fn reserve_recovery(&self, timeout: Duration) {
        let mut deadline = self.deadline.lock().unwrap_or_else(|e| e.into_inner());
        *deadline = (*deadline).max(Instant::now() + timeout);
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

    pub(super) fn verify_ref_command(&self) -> Result<Command, Error> {
        self.current()?;
        let mut command = git_command(&["update-ref", "--stdin"], &[]);
        configure_git_in_held_directory(&self.root, &mut command)
            .map_err(|_| Error::ExecutionUnavailable)?;
        Ok(command)
    }

    pub(super) async fn run_with_env(
        &self,
        args: &[&str],
        env: &[(&str, &OsStr)],
    ) -> Result<GitOutput, Error> {
        self.run_with_env_from(&self.root, args, env).await
    }

    pub(super) async fn run_with_env_from(
        &self,
        directory: &OwnedFd,
        args: &[&str],
        env: &[(&str, &OsStr)],
    ) -> Result<GitOutput, Error> {
        self.run_command_from(directory, git_command(args, env))
            .await
    }

    async fn run_command_from(
        &self,
        directory: &OwnedFd,
        command: Command,
    ) -> Result<GitOutput, Error> {
        self.current()?;
        let remaining = self
            .deadline
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .saturating_duration_since(Instant::now());
        let output = run_git_in_held_directory_capped(directory, command, remaining, OUTPUT_MAX)
            .await
            .map_err(|error| match error.kind() {
                ErrorKind::TimedOut => Error::TimedOut,
                _ => Error::ExecutionUnavailable,
            })?;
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
        // A prediction refuses what the merge itself would refuse.
        self.links_unchanged(a, b).await?;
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
        self.config_snapshot().await.map(|_| ())
    }

    pub(super) async fn config_snapshot(&self) -> Result<String, Error> {
        let raw = self
            .text(&["config", "--null", "--list", "--no-includes"])
            .await?;
        for record in raw.split_terminator('\0') {
            let (key, value) = record.split_once('\n').unwrap_or((record, ""));
            let key = key.to_ascii_lowercase();
            if !admitted_setting(&key, value) {
                // The middle part may name a branch, a remote or a private path.
                let section = key.split('.').next().unwrap_or_default();
                let last = key.rsplit('.').next().unwrap_or_default();
                return Err(Error::RefusedSetting(format!("{section}.{last}")));
            }
        }
        Ok(raw)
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
            // A tracked link is admitted here and compared by `preflight`; a gitlink never is.
            let link = mode.starts_with(LINK) && !is_attributes_file(name);
            if !(mode.starts_with("100") || link) || !safe_git_path(name) {
                return refused();
            }
            if is_attributes_file(name) {
                if let Some(target) = target {
                    if !self.merge_attributes {
                        let data = self.text(&["show", &format!("{target}:{name}")]).await?;
                        if !data.lines().all(admitted_attributes) {
                            return Err(Error::RefusedSetting("attributes".into()));
                        }
                    }
                } else {
                    let data = self.read_file(name).await?;
                    if !self.merge_attributes && !data.lines().all(admitted_attributes) {
                        return Err(Error::RefusedSetting("attributes".into()));
                    }
                }
            }
            names.push(name);
        }
        // A private index gives Git the incoming attributes without switching
        // the checkout or requiring check-attr --source (Git 2.40).
        let incoming = target.filter(|_| self.merge_attributes);
        let tracked = if incoming.is_some() {
            self.text(&["ls-files", "-z"]).await?
        } else {
            String::new()
        };
        for name in tracked.split_terminator('\0') {
            if !safe_git_path(name) {
                return refused();
            }
            names.push(name);
        }
        names.sort_unstable();
        names.dedup();
        let scratch = incoming
            .map(|_| tempfile::tempdir().map_err(|_| Error::ExecutionUnavailable))
            .transpose()?;
        let index = scratch.as_ref().map(|scratch| scratch.path().join("index"));
        let env = index
            .as_ref()
            .map(|index| [("GIT_INDEX_FILE", index.as_os_str())]);
        let env = env.as_ref().map_or(&[][..], |env| &env[..]);
        if let Some(target) = incoming {
            stdout(
                self.run_with_env(&["read-tree", "--no-recurse-submodules", target], env)
                    .await?,
            )?;
        }
        let configured = if self.merge_attributes {
            Some(self.attribute_config().await?)
        } else {
            None
        };
        self.check_attribute_view(&names, configured.as_ref(), None)
            .await?;
        if incoming.is_some() {
            self.check_attribute_view(&names, configured.as_ref(), Some(env))
                .await?;
        }
        Ok(())
    }

    async fn check_attribute_view(
        &self,
        names: &[&str],
        configured: Option<&BTreeSet<String>>,
        incoming: Option<&[(&str, &OsStr)]>,
    ) -> Result<(), Error> {
        // `diff` is left out: a named diff driver runs only through a `diff` setting, and
        // `config` admits none.
        const ATTRS: [&str; 3] = ["filter", "merge", "working-tree-encoding"];
        let mut rest = names;
        while !rest.is_empty() {
            let mut bytes = 0;
            let fit = rest.iter().take(ATTR_BATCH).take_while(|name| {
                // Each argument also takes a closing NUL and a pointer.
                bytes += name.len() + 1 + size_of::<usize>();
                bytes <= ATTR_BATCH_BYTES
            });
            // One name alone always goes; if the host refuses it, so does this check.
            let (batch, after) = rest.split_at(fit.count().max(1));
            rest = after;
            let mut args = vec!["check-attr", "-z"];
            if incoming.is_some() {
                args.push("--cached");
            }
            args.extend(ATTRS);
            args.push("--");
            args.extend_from_slice(batch);
            let attrs = stdout(
                self.run_with_env(&args, incoming.unwrap_or_default())
                    .await?,
            )?;
            let fields = attrs.split_terminator('\0').collect::<Vec<_>>();
            let asked = batch
                .iter()
                .flat_map(|name| ATTRS.map(|attribute| (*name, attribute)));
            if fields.len() != batch.len() * ATTRS.len() * 3 {
                return Err(Error::RefusedSetting("attributes".into()));
            }
            for ([path, attribute, value], asked) in fields.as_chunks::<3>().0.iter().zip(asked) {
                if (*path, *attribute) != asked {
                    return Err(Error::RefusedSetting("attributes".into()));
                }
                let Some(configured) = configured else {
                    if !matches!(*value, "unspecified" | "set" | "unset")
                        && !(*attribute == "merge" && matches!(*value, "text" | "binary"))
                    {
                        return Err(Error::RefusedSetting("attributes".into()));
                    }
                    continue;
                };
                let refused = match *attribute {
                    "filter" => ["clean", "smudge", "process", "required"]
                        .iter()
                        .any(|setting| configured.contains(&format!("filter.{value}.{setting}"))),
                    "merge" => {
                        configured.contains(&format!("merge.{value}.driver"))
                            || (*value == "unspecified" && configured.contains("merge.default"))
                    }
                    _ => {
                        !matches!(*value, "unspecified" | "set" | "unset")
                            && !value.eq_ignore_ascii_case("UTF-16")
                    }
                };
                if refused {
                    return Err(Error::RefusedSetting(format!("{attribute} at {path}")));
                }
            }
        }
        Ok(())
    }

    async fn attribute_config(&self) -> Result<BTreeSet<String>, Error> {
        // This command reads keys only. Git effects still use the sanitized config.
        self.config().await?;
        let refused = || Error::RefusedSetting("effective attribute configuration".into());
        if std::env::var_os("GIT_CONFIG_PARAMETERS").is_some_and(|value| !value.is_empty())
            || std::env::var_os("GIT_CONFIG_COUNT")
                .is_some_and(|value| !value.is_empty() && value != "0")
        {
            return Err(refused());
        }
        let mut command = clean_git();
        command.env_remove("GIT_CONFIG_NOSYSTEM");
        command.env_remove("GIT_CONFIG_GLOBAL");
        for key in [
            "HOME",
            "XDG_CONFIG_HOME",
            "GIT_CONFIG_NOSYSTEM",
            "GIT_CONFIG_SYSTEM",
            "GIT_CONFIG_GLOBAL",
        ] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        command.args(["config", "--null", "--name-only", "--list", "--includes"]);
        let result = self
            .run_command_from(&self.root, command)
            .await
            .and_then(stdout)
            .map_err(|_| refused())?;
        if !result.ends_with('\0') || result.split_terminator('\0').any(str::is_empty) {
            return Err(refused());
        }
        Ok(result.split_terminator('\0').map(str::to_owned).collect())
    }

    /// Every tracked link of a commit, with the blob that holds its target.
    async fn links(&self, commit: &str) -> Result<BTreeSet<(String, String)>, Error> {
        let tree = self.text(&["ls-tree", "-r", "-z", commit]).await?;
        tree.split_terminator('\0')
            .filter(|line| line.starts_with(LINK))
            .map(|line| {
                let (entry, name) = line.split_once('\t').ok_or(Error::RefusedCheckout)?;
                let blob = entry.rsplit(' ').next().ok_or(Error::RefusedCheckout)?;
                Ok((name.to_owned(), blob.to_owned()))
            })
            .collect()
    }

    /// Refuses a merge of two commits when a tracked link differs between them and their merge
    /// bases.
    async fn links_unchanged(&self, a: &str, b: &str) -> Result<(), Error> {
        let bases = self.run(&["merge-base", "--all", a, b]).await?;
        let bases = match bases.status {
            // Histories without a common commit have no base to compare.
            GitExit::Code(1) if bases.stdout.is_empty() => String::new(),
            _ => stdout(bases)?,
        };
        let mut others = vec![b];
        others.extend(bases.split_ascii_whitespace());
        self.same_links(a, &others).await
    }

    /// With the same links at the same paths in every commit, no path above one differs either.
    async fn same_links(&self, commit: &str, others: &[&str]) -> Result<(), Error> {
        let links = self.links(commit).await?;
        for other in others {
            let other = self.links(other).await?;
            if let Some((path, _)) = links.symmetric_difference(&other).next() {
                return Err(Error::RefusedLink(path.clone()));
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

    /// The check before a cherry-pick, which Git merges against the commit's own parent.
    pub(super) async fn preflight_pick(&self, commit: &str) -> Result<(), Error> {
        self.preflight(commit).await?;
        self.same_links("HEAD", &[&format!("{commit}^1")]).await
    }

    pub(super) async fn preflight(&self, target: &str) -> Result<(), Error> {
        self.preflight_with(target, |error| error).await
    }

    pub(super) async fn landing_preflight(&self, target: &str) -> Result<(), Error> {
        self.preflight_with(target, |error| match error {
            Error::ExecutionUnavailable | Error::TimedOut => {
                Error::RefusedSetting("attributes".into())
            }
            other => other,
        })
        .await
    }

    pub(super) async fn recheck_merge_attributes(&self, target: &str) -> Result<(), Error> {
        if self.merge_attributes {
            self.check_attrs(None).await?;
            self.check_attrs(Some(target)).await?;
            self.config().await?;
        }
        Ok(())
    }

    async fn preflight_with(
        &self,
        target: &str,
        attrs_error: impl Fn(Error) -> Error + Send,
    ) -> Result<(), Error> {
        self.config().await?;
        self.check_attrs(None).await.map_err(&attrs_error)?;
        self.check_attrs(Some(target)).await.map_err(attrs_error)?;
        self.links_unchanged("HEAD", target).await?;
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

    pub(super) async fn no_operation(&self) -> Result<(), Error> {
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
        Ok(())
    }

    pub(super) async fn idle(&self) -> Result<(), Error> {
        self.no_operation().await?;
        if !self.status().await?.is_empty() {
            return refused();
        }
        Ok(())
    }
}

pub(super) fn git_command(args: &[&str], env: &[(&str, &OsStr)]) -> Command {
    let mut command = clean_git();
    command
        .envs(env.iter().copied())
        .env("LC_ALL", "C")
        .env("GIT_EDITOR", "false")
        .args(
            FIXED
                .iter()
                .flat_map(|(key, value)| ["-c".to_owned(), format!("{key}={value}")]),
        )
        .args(args);
    command
}

/// Whether a lowercase key may hold this value. The list is closed: a setting is here because
/// every child overrides it, or because Git runs nothing and converts nothing on its account.
fn admitted_setting(key: &str, value: &str) -> bool {
    if value.contains(['\n', '\r']) {
        return false;
    }
    if let Some((name, fixed)) = FIXED
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(key))
    {
        return match *name {
            "core.hooksPath" => !value.is_empty(),
            "commit.gpgSign" | "gc.auto" => true,
            // `core.fsmonitor` among them: it can name a program. The oldest Git that Gobby
            // supports, 2.38, reads `false` as a boolean that turns it off.
            _ => value == *fixed,
        };
    }
    let part = |section: &str, last: &str| {
        key.strip_prefix(section)
            .and_then(|rest| rest.strip_suffix(last))
            .is_some_and(|name| !name.is_empty())
    };
    match key {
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
        | "extensions.objectformat"
        | "extensions.refstorage"
        | "init.defaultbranch"
        | "pull.rebase"
        | "pull.ff"
        | "push.default" => true,
        // Other tools write these; Git reads none of them.
        "coderabbit.basebranch" | "coderabbit.defaultbranch" => !value.is_empty(),
        _ if part("branch.", ".vscode-merge-base") => !value.is_empty(),
        _ => {
            part("branch.", ".remote")
                || part("branch.", ".merge")
                || part("remote.", ".url")
                || part("remote.", ".fetch")
        }
    }
}

fn admitted_attributes(line: &str) -> bool {
    let blanks = [' ', '\t', '\r'];
    line.trim_start_matches(blanks).starts_with('#')
        || line.split(blanks).all(|token| {
            token
                .strip_prefix("merge=")
                .is_none_or(|name| matches!(name, "text" | "binary"))
                && !token.starts_with("filter=")
                && !token.starts_with("working-tree-encoding=")
        })
}

fn is_attributes_file(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".gitattributes")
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
