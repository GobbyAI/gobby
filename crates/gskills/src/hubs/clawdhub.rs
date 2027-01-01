use super::{HubSkill, support::skill};

pub(super) fn search_rows(reply: &str) -> Vec<HubSkill> {
    reply
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with(['-', '✖', '✔', '\x1b']) {
                return None;
            }
            let (slug, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
            let rest = rest.trim_start();
            let versioned =
                rest.split_once(char::is_whitespace)
                    .and_then(|(version, description)| {
                        let version = version.strip_prefix('v')?;
                        (!version.is_empty()).then_some((version, description.trim()))
                    });
            let (version, description) =
                versioned.map_or((None, rest), |(version, body)| (Some(version), body));
            Some(skill(slug, slug, description, version, None))
        })
        .collect()
}

use std::{
    env,
    ffi::OsString,
    path::{Component, Path},
    time::{Duration, Instant},
};

use gobby_core::{
    child::{
        CancelSignal, Capture, Captured, ChildError, ChildSpec, EnvPolicy, LeaderExit, RunOutcome,
        RunSpec,
    },
    domain_error::DomainError,
    route_family::BoxFut,
};
use tokio::{fs, sync::OnceCell};

use super::{
    HubConfig, HubDownload, HubProvider,
    support::{invalid, unavailable},
};

const NOT_INSTALLED: &str = "ClawHub CLI not installed. Install with: npm i -g clawhub";
const NOT_FOUND: &str = "ClawHub CLI not found. Install with: npm i -g clawhub";
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const SEARCH_TIMEOUT: Duration = Duration::from_secs(30);
const INSTALL_TIMEOUT: Duration = Duration::from_secs(120);
const STDOUT_CAP: usize = 4 * 1024 * 1024;
const STDERR_CAP: usize = 1024 * 1024;

pub fn new(config: HubConfig) -> impl HubProvider {
    Client {
        token: config.auth_token,
        available: OnceCell::new(),
    }
}

struct Client {
    token: Option<String>,
    available: OnceCell<Result<(), DomainError>>,
}

impl Client {
    async fn check_available(&self) -> Result<(), DomainError> {
        self.available
            .get_or_init(|| async {
                let outcome = run([OsString::from("--cli-version")], PROBE_TIMEOUT).await?;
                check_bounds(&outcome)?;
                match outcome {
                    RunOutcome::Exited { code: 0, .. } => Ok(()),
                    _ => Err(unavailable(NOT_INSTALLED)),
                }
            })
            .await
            .clone()
    }

    async fn command(
        &self,
        command: &str,
        args: impl IntoIterator<Item = OsString>,
        timeout: Duration,
    ) -> Result<String, DomainError> {
        let token = self.token.as_deref();
        let outcome = run(command_args(command, token, args), timeout).await?;
        command_output(outcome, token)
    }
}

impl HubProvider for Client {
    fn search<'a>(
        &'a self,
        query: &'a str,
        limit: i64,
    ) -> BoxFut<'a, Result<Vec<HubSkill>, DomainError>> {
        Box::pin(async move {
            validate_positional(query, "query")?;
            self.check_available().await?;
            let args = [
                "--limit".into(),
                limit.to_string().into(),
                "--".into(),
                query.into(),
            ];
            Ok(search_rows(
                &self.command("search", args, SEARCH_TIMEOUT).await?,
            ))
        })
    }

    fn download<'a>(
        &'a self,
        slug: &'a str,
        version: Option<&'a str>,
        target: &'a Path,
    ) -> BoxFut<'a, Result<HubDownload, DomainError>> {
        Box::pin(async move {
            validate_positional(slug, "slug")?;
            self.check_available().await?;
            let mut args = Vec::new();
            if let Some(version) = version.filter(|value| !value.is_empty()) {
                args.extend([OsString::from("--version"), version.into()]);
            }
            args.extend([
                "--dir".into(),
                target.as_os_str().into(),
                "--force".into(),
                "--".into(),
                slug.into(),
            ]);
            self.command("install", args, INSTALL_TIMEOUT).await?;
            let path = installed_path(target, slug).await?;
            Ok(HubDownload {
                slug: slug.to_owned(),
                path,
                version: version.map(str::to_owned),
                provenance: None,
            })
        })
    }
}

async fn installed_path(target: &Path, slug: &str) -> Result<std::path::PathBuf, DomainError> {
    if fs::symlink_metadata(target.join("SKILL.md"))
        .await
        .is_ok_and(|file| file.is_file())
    {
        return Ok(target.to_path_buf());
    }
    let mut components = Path::new(slug).components();
    if let (Some(Component::Normal(name)), None) = (components.next(), components.next()) {
        let directory = target.join(name);
        if fs::symlink_metadata(&directory)
            .await
            .is_ok_and(|entry| entry.is_dir())
            && fs::symlink_metadata(directory.join("SKILL.md"))
                .await
                .is_ok_and(|file| file.is_file())
        {
            return Ok(directory);
        }
    }
    Err(unavailable("SKILL.md not found in ClawHub download"))
}

pub(super) fn command_args(
    command: &str,
    token: Option<&str>,
    args: impl IntoIterator<Item = OsString>,
) -> Vec<OsString> {
    let mut result = vec![command.into()];
    if let Some(token) = token.filter(|value| !value.is_empty()) {
        result.extend([OsString::from("--token"), token.into()]);
    }
    result.extend(args);
    result
}

pub(super) fn redact(message: &str, token: Option<&str>) -> String {
    token.filter(|value| !value.is_empty()).map_or_else(
        || message.to_owned(),
        |token| message.replace(token, "[REDACTED]"),
    )
}

fn validate_positional(value: &str, label: &str) -> Result<(), DomainError> {
    if value.starts_with('-') {
        return Err(invalid(format!("ClawHub {label} must not start with '-'")));
    }
    Ok(())
}

pub(super) fn command_output(
    outcome: RunOutcome,
    token: Option<&str>,
) -> Result<String, DomainError> {
    check_bounds(&outcome)?;
    match outcome {
        RunOutcome::Exited {
            code: 0, capture, ..
        } => String::from_utf8(capture.stdout)
            .map(|output| redact(&output, token).trim().to_owned())
            .map_err(|_| unavailable("ClawHub CLI output is not valid UTF-8")),
        RunOutcome::Exited { capture, .. } | RunOutcome::Signaled { capture, .. } => {
            let stderr = redact(&String::from_utf8_lossy(&capture.stderr), token);
            let message = if stderr.is_empty() {
                "Unknown error"
            } else {
                stderr.trim()
            };
            Err(unavailable(format!(
                "ClawHub CLI command failed: {message}"
            )))
        }
        RunOutcome::SpawnFailed(ChildError::ExecutableNotFound) => Err(unavailable(NOT_FOUND)),
        RunOutcome::SpawnFailed(error) => {
            Err(unavailable(format!("ClawHub CLI command failed: {error}")))
        }
        _ => Err(unavailable("ClawHub CLI command failed: Unknown error")),
    }
}

fn check_bounds(outcome: &RunOutcome) -> Result<(), DomainError> {
    let capture: &Captured = match outcome {
        RunOutcome::TimedOut { .. } => return Err(unavailable("ClawHub CLI command timed out")),
        RunOutcome::Exited { capture, .. } | RunOutcome::Signaled { capture, .. } => capture,
        _ => return Ok(()),
    };
    if capture.stdout_total > STDOUT_CAP as u64 {
        return Err(unavailable("ClawHub CLI stdout exceeds size limit"));
    }
    if capture.stderr_total > STDERR_CAP as u64 {
        return Err(unavailable("ClawHub CLI stderr exceeds size limit"));
    }
    if let Some(error) = capture.io {
        return Err(unavailable(format!("ClawHub CLI command failed: {error}")));
    }
    Ok(())
}

async fn run(
    args: impl IntoIterator<Item = OsString>,
    timeout: Duration,
) -> Result<RunOutcome, DomainError> {
    let cwd = env::current_dir()
        .map_err(|error| unavailable(format!("ClawHub CLI command failed: {error}")))?;
    let child = ChildSpec::new("clawhub", cwd).args(args).env(
        env::vars_os().collect(),
        EnvPolicy::Inherit {
            remove: &[],
            overlay: Default::default(),
        },
    );
    let spec = RunSpec {
        child,
        stdin: None,
        stdout: Capture::Head(STDOUT_CAP),
        stderr: Capture::Head(STDERR_CAP),
        leader_exit: LeaderExit::AwaitEof,
    };
    Ok(gobby_core::child::run(spec, Instant::now() + timeout, CancelSignal::new()).await)
}
