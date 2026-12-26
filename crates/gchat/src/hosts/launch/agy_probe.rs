#[cfg(unix)]
use std::ffi::{OsStr, OsString};
#[cfg(unix)]
use std::fs::{self, File};
#[cfg(unix)]
use std::io::{self, Read};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
#[cfg(unix)]
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
use gobby_core::child::{
    CancelSignal, Capture, ChildSpec, Cleanup, EnvPolicy, LeaderExit, ProviderEnvironment,
    RunOutcome, RunSpec, run,
};
use serde::Deserialize;
#[cfg(unix)]
use sha2::{Digest, Sha256};

#[cfg(unix)]
use super::{
    AgyExecutableIdentity, AgyHookProof, AgyLaunchBinding, SandboxPolicy, SandboxSnapshot,
    TurnIdentity, hook_environment_hash, hook_registration_hash, sandbox_policy_hash,
};

const LISTING_LIMIT: usize = 1024 * 1024;
#[cfg(unix)]
const VERSION_LIMIT: usize = 128;
#[cfg(unix)]
const WITNESSED_VERSION: &str = "1.1.21";
#[cfg(unix)]
pub const AGY_LAUNCH_NONCE_ENV: &str = "GOBBY_AGY_LAUNCH_NONCE";
#[cfg(unix)]
const HOOKS_DISABLED_ENV: &str = "GOBBY_HOOKS_DISABLED";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Listing {
    #[serde(rename = "conversation_id")]
    _conversation_id: String,
    status: String,
    response: String,
    #[serde(rename = "duration_seconds")]
    _duration_seconds: f64,
    num_turns: u64,
    usage: Usage,
    command: ListingCommand,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Usage {
    cache_read_tokens: u64,
    input_tokens: u64,
    output_tokens: u64,
    thinking_tokens: u64,
    total_tokens: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListingCommand {
    name: String,
    data: ListingData,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListingData {
    hooks: Vec<ListingHook>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListingHook {
    name: String,
    source: String,
    enabled: bool,
    actions: Vec<ListingAction>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListingAction {
    event: String,
    #[serde(rename = "type")]
    kind: String,
    command: String,
    matcher: String,
    timeout_seconds: u64,
}

#[derive(Debug, PartialEq, Eq)]
enum ListingError {
    InvalidResponse,
    ManagedGateMissing,
}

fn validate_hook_listing(
    output: &[u8],
    registration_source: &str,
    managed_command: &str,
) -> Result<(), ListingError> {
    if output.len() > LISTING_LIMIT {
        return Err(ListingError::InvalidResponse);
    }
    let listing: Listing =
        serde_json::from_slice(output).map_err(|_| ListingError::InvalidResponse)?;
    let usage = listing.usage;
    if listing.status != "SUCCESS"
        || !listing.response.is_empty()
        || listing.num_turns != 0
        || listing.command.name != "hooks"
        || [
            usage.cache_read_tokens,
            usage.input_tokens,
            usage.output_tokens,
            usage.thinking_tokens,
            usage.total_tokens,
        ] != [0; 5]
    {
        return Err(ListingError::InvalidResponse);
    }
    if listing.command.data.hooks.iter().any(|hook| {
        hook.name == "gobby"
            && hook.enabled
            && hook.source == registration_source
            && hook.actions.iter().any(|action| {
                action.event == "PreToolUse"
                    && action.kind == "command"
                    && action.command == managed_command
                    && action.matcher == "*"
                    && action.timeout_seconds >= 45
            })
    }) {
        Ok(())
    } else {
        Err(ListingError::ManagedGateMissing)
    }
}

/// Inputs pinned by the daemon for one managed SRT launch.
#[cfg(unix)]
pub struct PreparedAgyProbe {
    pub target: TurnIdentity,
    pub executable: PathBuf,
    pub executable_hash: [u8; 32],
    pub cwd: PathBuf,
    pub chat_environment: ProviderEnvironment,
    pub slash_commands_enabled: bool,
    pub hook_registration: PathBuf,
    pub installed_ghook: PathBuf,
    pub sandbox_argv: Vec<OsString>,
    pub srt_config: PathBuf,
    pub srt_config_hash: [u8; 32],
    pub sandbox: SandboxSnapshot,
    pub timeout: Duration,
}

#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
pub enum ProbeError {
    Unavailable,
    SlashCommandsDisabled,
    DisabledHookEnvironment,
    MissingRegistration,
    UnpinnedSandbox,
    UnsupportedVersion,
    ExecutableChanged,
    InvalidListing,
    TimedOut,
}

#[cfg(unix)]
#[derive(PartialEq, Eq)]
struct ProbeFiles {
    executable: AgyExecutableIdentity,
    registration: [u8; 32],
    ghook: [u8; 32],
    wrapper: [u8; 32],
    runner: Option<[u8; 32]>,
    command: String,
}

#[cfg(unix)]
impl PreparedAgyProbe {
    fn inspect_files(&self) -> Result<ProbeFiles, ProbeError> {
        let mut executable =
            canonical_file(&self.executable, true).map_err(|_| ProbeError::ExecutableChanged)?;
        let metadata = executable
            .metadata()
            .map_err(|_| ProbeError::ExecutableChanged)?;
        if file_hash(&mut executable).map_err(|_| ProbeError::ExecutableChanged)?
            != self.executable_hash
        {
            return Err(ProbeError::ExecutableChanged);
        }
        let executable = AgyExecutableIdentity {
            volume: metadata.dev(),
            file: metadata.ino(),
            size: metadata.len(),
            modified: metadata
                .modified()
                .map_err(|_| ProbeError::ExecutableChanged)?,
        };

        let registration =
            read_bounded(&self.hook_registration).map_err(|_| ProbeError::MissingRegistration)?;
        let ghook = canonical_file(&self.installed_ghook, true)
            .and_then(file_hash)
            .map_err(|_| ProbeError::MissingRegistration)?;
        let command =
            managed_command(&self.installed_ghook).ok_or(ProbeError::MissingRegistration)?;
        if !contains_managed_registration(&registration, &command) {
            return Err(ProbeError::MissingRegistration);
        }

        let config = read_bounded(&self.srt_config).map_err(|_| ProbeError::UnpinnedSandbox)?;
        if <[u8; 32]>::from(Sha256::digest(&config)) != self.srt_config_hash
            || !config_denies_own_write(&config, &self.srt_config)
        {
            return Err(ProbeError::UnpinnedSandbox);
        }
        let (wrapper, runner) = self.sandbox_files()?;
        Ok(ProbeFiles {
            executable,
            registration: hook_registration_hash(&registration),
            ghook,
            wrapper,
            runner,
            command,
        })
    }

    fn sandbox_files(&self) -> Result<([u8; 32], Option<[u8; 32]>), ProbeError> {
        let [
            prefix @ ..,
            settings,
            config,
            violations,
            report,
            separator,
            executable,
        ] = self.sandbox_argv.as_slice()
        else {
            return Err(ProbeError::UnpinnedSandbox);
        };
        let (wrapper, runner) = match prefix {
            [wrapper] => (wrapper, None),
            [wrapper, runner] => (wrapper, Some(runner)),
            _ => return Err(ProbeError::UnpinnedSandbox),
        };
        if settings != "--settings"
            || config != self.srt_config.as_os_str()
            || violations != "--violations"
            || !Path::new(report).is_absolute()
            || separator != "--"
            || executable != self.executable.as_os_str()
        {
            return Err(ProbeError::UnpinnedSandbox);
        }
        let wrapper = canonical_file(Path::new(wrapper), true)
            .and_then(file_hash)
            .map_err(|_| ProbeError::UnpinnedSandbox)?;
        let runner = runner
            .map(|path| canonical_file(Path::new(path), false).and_then(file_hash))
            .transpose()
            .map_err(|_| ProbeError::UnpinnedSandbox)?;
        Ok((wrapper, runner))
    }
}

#[cfg(unix)]
fn canonical_file(path: &Path, executable: bool) -> io::Result<File> {
    if !path.is_absolute() || fs::canonicalize(path)? != path || !fs::metadata(path)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid pinned file",
        ));
    }
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || executable && metadata.permissions().mode() & 0o111 == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid pinned file mode",
        ));
    }
    Ok(file)
}

#[cfg(unix)]
fn file_hash(mut file: impl Read) -> io::Result<[u8; 32]> {
    let mut digest = Sha256::new();
    let mut buffer = [0; 16 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            return Ok(digest.finalize().into());
        }
        digest.update(&buffer[..count]);
    }
}

#[cfg(unix)]
fn read_bounded(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    canonical_file(path, false)?
        .take(LISTING_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > LISTING_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "oversized pinned file",
        ));
    }
    Ok(bytes)
}

#[cfg(unix)]
fn managed_command(path: &Path) -> Option<String> {
    let path = path.to_str()?;
    let command = if path
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&c))
    {
        format!("{path} --cli agy --type PreToolUse")
    } else {
        format!(
            "'{}' --cli agy --type PreToolUse",
            path.replace('\'', "'\"'\"'")
        )
    };
    Some(command)
}

#[cfg(unix)]
fn contains_managed_registration(bytes: &[u8], command: &str) -> bool {
    #[derive(Deserialize)]
    struct Registration {
        gobby: Hooks,
    }
    #[derive(Deserialize)]
    struct Hooks {
        #[serde(rename = "PreToolUse")]
        pre_tool_use: Vec<Group>,
    }
    #[derive(Deserialize)]
    struct Group {
        matcher: String,
        hooks: Vec<Action>,
    }
    #[derive(Deserialize)]
    struct Action {
        #[serde(rename = "type")]
        kind: String,
        command: String,
        timeout: u64,
    }
    serde_json::from_slice::<Registration>(bytes).is_ok_and(|registration| {
        registration.gobby.pre_tool_use.iter().any(|group| {
            group.matcher == "*"
                && group.hooks.iter().any(|action| {
                    action.kind == "command" && action.command == command && action.timeout >= 45
                })
        })
    })
}

#[cfg(unix)]
fn config_denies_own_write(bytes: &[u8], path: &Path) -> bool {
    serde_json::from_slice::<serde_json::Value>(bytes).is_ok_and(|config| {
        config
            .pointer("/filesystem/denyWrite")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|entries| {
                entries
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .any(|entry| Path::new(entry) == path)
            })
    })
}

#[cfg(unix)]
async fn read_probe_files(prepared: &Arc<PreparedAgyProbe>) -> Result<ProbeFiles, ProbeError> {
    let prepared = Arc::clone(prepared);
    tokio::task::spawn_blocking(move || prepared.inspect_files())
        .await
        .map_err(|_| ProbeError::Unavailable)?
}

#[cfg(unix)]
fn check_same_files(before: &ProbeFiles, after: &ProbeFiles) -> Result<(), ProbeError> {
    if before.executable != after.executable {
        return Err(ProbeError::ExecutableChanged);
    }
    if before.registration != after.registration || before.ghook != after.ghook {
        return Err(ProbeError::MissingRegistration);
    }
    if before.wrapper != after.wrapper || before.runner != after.runner {
        return Err(ProbeError::UnpinnedSandbox);
    }
    Ok(())
}

#[cfg(unix)]
async fn probe_output(
    prepared: &PreparedAgyProbe,
    directory: &Arc<File>,
    args: &[&str],
    limit: usize,
    deadline: Instant,
    failed: ProbeError,
) -> Result<Vec<u8>, ProbeError> {
    let Some((program, wrapper_args)) = prepared.sandbox_argv.split_first() else {
        return Err(ProbeError::UnpinnedSandbox);
    };
    let child = ChildSpec::new(program, &prepared.cwd)
        .args(
            wrapper_args
                .iter()
                .map(OsString::as_os_str)
                .chain(args.iter().map(OsStr::new)),
        )
        .env(
            prepared.chat_environment.clone(),
            EnvPolicy::Inherit {
                remove: &[],
                overlay: [(HOOKS_DISABLED_ENV.into(), "1".into())].into(),
            },
        );
    let spec = RunSpec {
        child,
        stdin: None,
        stdout: Capture::Head(limit),
        stderr: Capture::Head(0),
        leader_exit: LeaderExit::AwaitEof,
    }
    .with_working_directory(Arc::clone(directory));
    match run(spec, deadline, CancelSignal::new()).await {
        RunOutcome::Exited {
            code: 0,
            capture,
            cleanup: Cleanup::Confirmed,
        } if capture.stdout_total <= limit as u64 && capture.io.is_none() => Ok(capture.stdout),
        RunOutcome::TimedOut { .. } => Err(ProbeError::TimedOut),
        _ => Err(failed),
    }
}

/// Verify one prepared launch and issue a proof bound to its final chat environment.
#[cfg(unix)]
pub async fn issue_agy_hook_proof(prepared: PreparedAgyProbe) -> Result<AgyHookProof, ProbeError> {
    if !prepared.slash_commands_enabled {
        return Err(ProbeError::SlashCommandsDisabled);
    }
    if prepared
        .chat_environment
        .contains_key(OsStr::new(HOOKS_DISABLED_ENV))
    {
        return Err(ProbeError::DisabledHookEnvironment);
    }
    if !matches!(prepared.sandbox.policy, SandboxPolicy::Enabled(_)) {
        return Err(ProbeError::UnpinnedSandbox);
    }
    if prepared
        .chat_environment
        .get(OsStr::new(AGY_LAUNCH_NONCE_ENV))
        .and_then(|nonce| nonce.to_str())
        .and_then(|nonce| uuid::Uuid::parse_str(nonce).ok())
        .is_none_or(|nonce| nonce.get_version_num() != 4)
    {
        return Err(ProbeError::Unavailable);
    }
    let deadline = Instant::now()
        .checked_add(prepared.timeout)
        .ok_or(ProbeError::TimedOut)?;
    let cwd = prepared.cwd.clone();
    let directory = tokio::task::spawn_blocking(move || {
        if !cwd.is_absolute() || fs::canonicalize(&cwd)? != cwd {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid probe directory",
            ));
        }
        let directory = File::open(cwd)?;
        if !directory.metadata()?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid probe directory",
            ));
        }
        Ok(Arc::new(directory))
    })
    .await
    .map_err(|_| ProbeError::Unavailable)?
    .map_err(|_| ProbeError::Unavailable)?;
    let prepared = Arc::new(prepared);
    let before = read_probe_files(&prepared).await?;
    let version = probe_output(
        &prepared,
        &directory,
        &["--version"],
        VERSION_LIMIT,
        deadline,
        ProbeError::UnsupportedVersion,
    )
    .await?;
    if std::str::from_utf8(&version).map(str::trim) != Ok(WITNESSED_VERSION) {
        return Err(ProbeError::UnsupportedVersion);
    }
    check_same_files(&before, &read_probe_files(&prepared).await?)?;
    let listing = probe_output(
        &prepared,
        &directory,
        &["-p", "/hooks", "--output-format", "json"],
        LISTING_LIMIT,
        deadline,
        ProbeError::InvalidListing,
    )
    .await?;
    check_same_files(&before, &read_probe_files(&prepared).await?)?;
    if Instant::now() >= deadline {
        return Err(ProbeError::TimedOut);
    }
    let source = prepared
        .hook_registration
        .to_str()
        .ok_or(ProbeError::MissingRegistration)?;
    validate_hook_listing(&listing, source, &before.command)
        .map_err(|_| ProbeError::InvalidListing)?;
    Ok(AgyHookProof {
        binding: AgyLaunchBinding {
            provider: "agy".into(),
            target: prepared.target.clone(),
            executable: prepared.executable.clone(),
            executable_identity: before.executable,
            cwd: prepared.cwd.clone(),
            hook_registration: before.registration,
            hook_environment: hook_environment_hash(&prepared.chat_environment),
            sandbox_policy: sandbox_policy_hash(&prepared.sandbox),
        },
    })
}

#[cfg(test)]
#[path = "agy_probe/tests.rs"]
mod tests;
