//! A push uses a private Git directory and the captured destination and source tip.

use std::ffi::OsStr;
use std::fs::File;
use std::os::fd::OwnedFd;
use std::path::Path;

use gobby_core::{
    git_child::{GitExit, GitOutput},
    held_directory,
};
use rustix::fs::{AtFlags, Mode, OFlags, fstat, openat, statat, unlinkat};

use super::{
    ChangeError, CheckoutAuthority, GitVerificationError, GuardedCheckout, PushError, checked_oid,
};
use crate::merge::repository::{Repository, stdout};

const SSH: &str = "ssh -F /dev/null -oBatchMode=yes -oStrictHostKeyChecking=yes -oForwardAgent=no";
const RECEIVE: &str = "--receive-pack=git -c core.bare=true -c core.hooksPath=/dev/null -c core.fsmonitor=false receive-pack";
const CONFIG_LOCK: &str = "config.lock";

// Hold Git's config lock while verifying the mapping and publishing its tracking ref.
struct ConfigLock {
    directory: File,
    marker: OwnedFd,
}

impl ConfigLock {
    async fn take(repository: &Repository) -> Result<Self, GitVerificationError> {
        let directory = repository.common_directory().await?;
        let marker = openat(
            &directory,
            CONFIG_LOCK,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|_| GitVerificationError::RefusedCheckout)?;
        Ok(Self { directory, marker })
    }
}

impl Drop for ConfigLock {
    fn drop(&mut self) {
        if let (Ok(owned), Ok(named)) = (
            fstat(&self.marker),
            statat(&self.directory, CONFIG_LOCK, AtFlags::SYMLINK_NOFOLLOW),
        ) && (owned.st_dev, owned.st_ino) == (named.st_dev, named.st_ino)
        {
            let _ = unlinkat(&self.directory, CONFIG_LOCK, AtFlags::empty());
        }
    }
}

enum Destination<'a> {
    File {
        held: OwnedFd,
        display: &'a str,
    },
    Network {
        url: &'a str,
        protocol: &'static str,
    },
}

impl<'a> Destination<'a> {
    fn parse(url: &'a str) -> Option<Self> {
        if url.chars().any(char::is_control) || url.contains(['?', '#', '\\']) {
            return None;
        }
        if let Some(path) = url
            .strip_prefix("file://")
            .or_else(|| url.starts_with('/').then_some(url))
        {
            let path = Path::new(path);
            if !path.is_absolute()
                || url.contains(['@', '%'])
                || path.canonicalize().ok()?.as_path() != path
                || !path.join("objects").symlink_metadata().ok()?.is_dir()
                || !path.join("HEAD").symlink_metadata().ok()?.is_file()
                || path.join(".git").symlink_metadata().is_ok()
            {
                return None;
            }
            return Some(Self::File {
                held: held_directory::open(path).ok()?.into(),
                display: url,
            });
        }
        if let Some(rest) = url.strip_prefix("https://") {
            let host = rest.split('/').next()?;
            return checked_host(host).then_some(Self::Network {
                url,
                protocol: "https",
            });
        }
        if let Some(rest) = url.strip_prefix("ssh://") {
            let (authority, _) = rest.split_once('/')?;
            return checked_ssh_authority(authority).then_some(Self::Network {
                url,
                protocol: "ssh",
            });
        }
        if !url.contains("://")
            && let Some((authority, path)) = url.split_once(':')
            && !path.is_empty()
            && !path.starts_with([':', '-'])
            && checked_ssh_authority(authority)
        {
            return Some(Self::Network {
                url,
                protocol: "ssh",
            });
        }
        None
    }

    fn protocol(&self) -> &'static str {
        match self {
            Self::File { .. } => "file",
            Self::Network { protocol, .. } => protocol,
        }
    }

    fn argument(&self) -> &str {
        match self {
            Self::File { .. } => ".",
            Self::Network { url, .. } => url,
        }
    }

    async fn dispatch(
        &self,
        repository: &Repository,
        args: &[&str],
        env: &[(&str, &OsStr)],
    ) -> Result<GitOutput, GitVerificationError> {
        match self {
            Self::File { held, .. } => repository.run_with_env_from(held, args, env).await,
            Self::Network { .. } => repository.run_with_env(args, env).await,
        }
    }

    fn response(&self, mut output: GitOutput) -> GitOutput {
        match self {
            Self::File { display, .. } => {
                if let Some(rest) = output.stderr.strip_prefix(b"To .\n") {
                    let mut stderr = format!("To {display}\n").into_bytes();
                    stderr.extend_from_slice(rest);
                    output.stderr = stderr;
                }
            }
            Self::Network { .. } => {
                output.stdout.clear();
                output.stderr.clear();
            }
        }
        output
    }
}

fn checked_host(host: &str) -> bool {
    !host.is_empty()
        && !host.starts_with('-')
        && host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".:-[]".contains(&byte))
}

fn checked_ssh_authority(authority: &str) -> bool {
    match authority.split_once('@') {
        Some((user, host)) => {
            !user.is_empty()
                && !user.starts_with('-')
                && user
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
                && checked_host(host)
        }
        None => checked_host(authority),
    }
}

struct Tracking {
    reference: String,
    previous: Option<String>,
}

impl GuardedCheckout {
    /// Publish one local branch to one named remote branch using an approved transport.
    pub async fn push<A: CheckoutAuthority>(
        &self,
        authority: &A,
        remote: &str,
        source: &str,
        target: &str,
        force_with_lease: bool,
    ) -> Result<GitOutput, PushError<A::Error>> {
        let repository = &self.0;
        let source = format!("refs/heads/{source}");
        let target = format!("refs/heads/{target}");
        let tracking_prefix = format!("refs/remotes/{remote}/");
        repository.verify().await.map_err(refused)?;
        for reference in [&source, &target, &format!("{tracking_prefix}check")] {
            repository
                .text(&["check-ref-format", reference])
                .await
                .map_err(refused)?;
        }
        let source_oid = repository.oid(&source).await.map_err(refused)?;
        let config = repository.config_snapshot().await.map_err(refused)?;
        let url_key = format!("remote.{remote}.url");
        let urls: Vec<_> = config_values(&config, &url_key).collect();
        let url = match urls.as_slice() {
            [] => return Err(PushError::MissingRemote),
            [url] => url,
            _ => return Err(PushError::RefusedRemote),
        };
        let destination = Destination::parse(url).ok_or(PushError::RefusedRemote)?;
        let fetch_key = format!("remote.{remote}.fetch");
        let tracking = tracking(
            repository,
            config_values(&config, &fetch_key),
            &target,
            &tracking_prefix,
        )
        .await
        .map_err(refused)?;
        let previous = tracking
            .as_ref()
            .and_then(|tracking| tracking.previous.as_deref());
        let lease = format!(
            "--force-with-lease={target}:{}",
            previous.unwrap_or_default()
        );

        let scratch =
            tempfile::tempdir().map_err(|_| refused(GitVerificationError::ExecutionUnavailable))?;
        let (scratch_path, alternate) = prepare_push(repository, &scratch, &source, &source_oid)
            .await
            .map_err(refused)?;
        let env = [
            ("GIT_DIR", scratch_path),
            ("GIT_ALTERNATE_OBJECT_DIRECTORIES", alternate.as_os_str()),
            ("GIT_ALLOW_PROTOCOL", OsStr::new(destination.protocol())),
            ("GIT_SSH_COMMAND", OsStr::new(SSH)),
            ("GIT_SSH_VARIANT", OsStr::new("ssh")),
            ("HOME", scratch_path),
            ("XDG_CONFIG_HOME", scratch_path),
        ];
        let refspec = format!("{source}:{target}");
        let mut args = vec![
            "-c",
            "http.followRedirects=false",
            "push",
            "--no-verify",
            "--no-follow-tags",
            "--recurse-submodules=no",
        ];
        if matches!(destination, Destination::File { .. }) {
            args.push(RECEIVE);
        }
        if force_with_lease {
            args.push(&lease);
        }
        args.extend(["--", destination.argument(), &refspec]);
        authority
            .check()
            .await
            .map_err(|error| PushError::Change(ChangeError::Denied(error)))?;
        let result = destination.dispatch(repository, &args, &env).await;
        authority.check().await.map_err(|_| unsettled())?;
        let output = result.map_err(|_| unsettled())?;
        if output.status != GitExit::Code(0) {
            return Err(unsettled());
        }
        if let Some(tracking) = tracking {
            let _lock = ConfigLock::take(repository)
                .await
                .map_err(|_| unsettled())?;
            let live = repository
                .config_snapshot()
                .await
                .map_err(|_| unsettled())?;
            if !config_values(&config, &url_key).eq(config_values(&live, &url_key))
                || !config_values(&config, &fetch_key).eq(config_values(&live, &fetch_key))
                || !is_direct(repository, &tracking.reference)
                    .await
                    .map_err(|_| unsettled())?
            {
                return Err(unsettled());
            }
            let zero = "0".repeat(source_oid.len());
            let expected = tracking.previous.as_deref().unwrap_or(&zero);
            authority.check().await.map_err(|_| unsettled())?;
            let updated = repository
                .run(&[
                    "update-ref",
                    "--no-deref",
                    &tracking.reference,
                    &source_oid,
                    expected,
                ])
                .await;
            authority.check().await.map_err(|_| unsettled())?;
            if !updated.is_ok_and(|updated| updated.status == GitExit::Code(0)) {
                return Err(unsettled());
            }
        }
        Ok(destination.response(output))
    }
}

fn refused<E>(error: GitVerificationError) -> PushError<E> {
    PushError::Change(ChangeError::Refused(error))
}

fn unsettled<E>() -> PushError<E> {
    PushError::Change(ChangeError::Unsettled)
}

async fn is_direct(repository: &Repository, reference: &str) -> Result<bool, GitVerificationError> {
    match repository
        .run(&["symbolic-ref", "--quiet", "--no-recurse", reference])
        .await?
        .status
    {
        GitExit::Code(0) => Ok(false),
        GitExit::Code(1) => Ok(true),
        _ => Err(GitVerificationError::ExecutionUnavailable),
    }
}

async fn prepare_push<'a>(
    repository: &Repository,
    scratch: &'a tempfile::TempDir,
    source: &str,
    oid: &str,
) -> Result<(&'a OsStr, std::path::PathBuf), GitVerificationError> {
    let path = scratch.path();
    let path_str = path
        .to_str()
        .ok_or(GitVerificationError::ExecutionUnavailable)?;
    let objects = repository
        .text(&[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ])
        .await?;
    let alternate = std::path::PathBuf::from(objects);
    if !alternate.is_absolute() || alternate.as_os_str().as_encoded_bytes().contains(&b':') {
        return Err(GitVerificationError::RefusedCheckout);
    }
    checked_oid(oid)?;
    let format = if oid.len() == 64 {
        "--object-format=sha256"
    } else {
        "--object-format=sha1"
    };
    repository
        .text(&["init", "--bare", "--template=", format, path_str])
        .await?;
    stdout(
        repository
            .run_with_env(
                &["update-ref", source, oid],
                &[
                    ("GIT_DIR", path.as_os_str()),
                    ("GIT_ALTERNATE_OBJECT_DIRECTORIES", alternate.as_os_str()),
                ],
            )
            .await?,
    )?;
    Ok((path.as_os_str(), alternate))
}

fn config_values<'a>(config: &'a str, key: &'a str) -> impl Iterator<Item = &'a str> {
    config.split_terminator('\0').filter_map(move |record| {
        let (name, value) = record.split_once('\n')?;
        (name == key).then_some(value)
    })
}

async fn tracking<'a>(
    repository: &Repository,
    fetch: impl Iterator<Item = &'a str>,
    target: &str,
    prefix: &str,
) -> Result<Option<Tracking>, GitVerificationError> {
    let mut mapped = None;
    for entry in fetch {
        if let Some(negative) = entry.strip_prefix('^') {
            if ref_match(negative, target).is_some() {
                return Ok(None);
            }
            continue;
        }
        if let Some((from, to)) = entry.trim_start_matches('+').split_once(':')
            && let Some(part) = ref_match(from, target)
            && mapped.is_none()
        {
            mapped = Some(to.replace('*', part));
        }
    }
    let Some(reference) = mapped else {
        return Ok(None);
    };
    if !reference.starts_with(prefix) {
        return Err(GitVerificationError::RefusedSetting("remote.fetch".into()));
    }
    repository.text(&["check-ref-format", &reference]).await?;
    if !is_direct(repository, &reference).await? {
        return Err(GitVerificationError::RefusedSetting(
            "remote.fetch symbolic ref".into(),
        ));
    }
    let state = repository
        .run(&[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &reference,
        ])
        .await?;
    let previous = match state.status {
        GitExit::Code(0) => Some(stdout(state)?),
        GitExit::Code(1) => None,
        _ => return Err(GitVerificationError::ExecutionUnavailable),
    };
    Ok(Some(Tracking {
        reference,
        previous,
    }))
}

fn ref_match<'a>(pattern: &str, reference: &'a str) -> Option<&'a str> {
    if let Some((prefix, suffix)) = pattern.split_once('*') {
        return reference.strip_prefix(prefix)?.strip_suffix(suffix);
    }
    (pattern == reference).then_some("")
}
