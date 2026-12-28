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
const WITNESSED_SRT_VERSION: &str = "0.0.79";
#[cfg(unix)]
const SRT_PACKAGE: &str = "@anthropic-ai/sandbox-runtime";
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
    runner: [u8; 32],
    runtime_manifest: [u8; 32],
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
        if <[u8; 32]>::from(Sha256::digest(&config)) != self.srt_config_hash {
            return Err(ProbeError::UnpinnedSandbox);
        }
        let (wrapper_path, runner_path) = self.sandbox_paths()?;
        let wrapper = canonical_file(wrapper_path, true)
            .and_then(file_hash)
            .map_err(|_| ProbeError::UnpinnedSandbox)?;
        let runner = canonical_file(runner_path, false)
            .and_then(file_hash)
            .map_err(|_| ProbeError::UnpinnedSandbox)?;
        let install_root = runner_path.parent().ok_or(ProbeError::UnpinnedSandbox)?;
        let manifest_path = install_root
            .join("node_modules")
            .join(SRT_PACKAGE)
            .join("package.json");
        let runtime_manifest = read_runtime_manifest(&manifest_path)?;
        verify_write_policy(
            &config,
            &self.chat_environment,
            install_root,
            &[
                &self.hook_registration,
                &self.installed_ghook,
                &self.srt_config,
                wrapper_path,
                runner_path,
                &self.executable,
                &manifest_path,
            ],
        )?;
        verify_install_tree(install_root).map_err(|_| ProbeError::UnpinnedSandbox)?;
        Ok(ProbeFiles {
            executable,
            registration: hook_registration_hash(&registration),
            ghook,
            wrapper,
            runner,
            runtime_manifest,
            command,
        })
    }

    fn sandbox_paths(&self) -> Result<(&Path, &Path), ProbeError> {
        let [
            wrapper,
            runner,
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
        if settings != "--settings"
            || config != self.srt_config.as_os_str()
            || violations != "--violations"
            || !Path::new(report).is_absolute()
            || separator != "--"
            || executable != self.executable.as_os_str()
        {
            return Err(ProbeError::UnpinnedSandbox);
        }
        Ok((Path::new(wrapper), Path::new(runner)))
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
fn read_runtime_manifest(path: &Path) -> Result<[u8; 32], ProbeError> {
    #[derive(Deserialize)]
    struct Package<'a> {
        name: &'a str,
        version: &'a str,
    }

    let bytes = read_bounded(path).map_err(|_| ProbeError::UnpinnedSandbox)?;
    let package: Package<'_> =
        serde_json::from_slice(&bytes).map_err(|_| ProbeError::UnpinnedSandbox)?;
    if package.name != SRT_PACKAGE || package.version != WITNESSED_SRT_VERSION {
        return Err(ProbeError::UnpinnedSandbox);
    }
    Ok(Sha256::digest(&bytes).into())
}

#[cfg(unix)]
fn verify_write_policy(
    bytes: &[u8],
    environment: &ProviderEnvironment,
    install_root: &Path,
    protected: &[&Path],
) -> Result<(), ProbeError> {
    #[derive(Deserialize)]
    struct Config {
        filesystem: Filesystem,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields, rename_all = "camelCase")]
    struct Filesystem {
        allow_write: Vec<String>,
        deny_write: Vec<String>,
        #[serde(default)]
        disabled: bool,
        #[serde(rename = "allowRead")]
        _allow_read: Option<Vec<serde_json::Value>>,
        #[serde(rename = "denyRead")]
        _deny_read: Option<Vec<serde_json::Value>>,
        #[serde(rename = "allowGitConfig", default)]
        _allow_git_config: bool,
    }

    let Config { filesystem } =
        serde_json::from_slice(bytes).map_err(|_| ProbeError::UnpinnedSandbox)?;
    if filesystem.disabled {
        return Err(ProbeError::UnpinnedSandbox);
    }
    let mut allowed = filesystem
        .allow_write
        .iter()
        .map(|entry| {
            let (path, _) = write_entry(entry)?;
            resolve_write_grant(path).map_err(|_| ProbeError::UnpinnedSandbox)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut denied = Vec::new();
    for entry in &filesystem.deny_write {
        let (path, glob) = write_entry(entry)?;
        if !glob
            && let Ok(resolved) = fs::canonicalize(path)
            && resolved.as_os_str() == path.as_os_str()
        {
            denied.push(resolved);
        }
    }

    let home = environment
        .get(OsStr::new("HOME"))
        .map(Path::new)
        .filter(|home| home.is_absolute() && home.is_dir())
        .ok_or(ProbeError::UnpinnedSandbox)?;
    // SRT 0.0.79 adds these writable defaults to the rendered allowWrite list.
    // Model /dev as writable because some of its default entries are process-local aliases.
    for path in [
        PathBuf::from("/dev"),
        PathBuf::from("/tmp/claude"),
        PathBuf::from("/private/tmp/claude"),
        home.join(".npm/_logs"),
        home.join(".claude/debug"),
    ] {
        allowed.push(resolve_write_grant(&path).map_err(|_| ProbeError::UnpinnedSandbox)?);
    }

    if allowed
        .iter()
        .any(|grant| install_root.starts_with(grant) || grant.starts_with(install_root))
        && !denied.iter().any(|deny| install_root.starts_with(deny))
    {
        return Err(ProbeError::UnpinnedSandbox);
    }
    for file in protected {
        if allowed.iter().any(|grant| file.starts_with(grant))
            && !denied.iter().any(|deny| file.starts_with(deny))
        {
            return Err(ProbeError::UnpinnedSandbox);
        }
    }
    Ok(())
}

#[cfg(unix)]
fn write_entry(entry: &str) -> Result<(&Path, bool), ProbeError> {
    let path = Path::new(entry);
    if !path.is_absolute() || entry.split('/').any(|part| matches!(part, "." | "..")) {
        return Err(ProbeError::UnpinnedSandbox);
    }
    let Some(first_glob) = entry.find(['*', '?', '[', ']']) else {
        return Ok((path, false));
    };
    // A literal grant on the enclosing directory covers every match of the glob.
    let separator = entry[..first_glob]
        .rfind('/')
        .ok_or(ProbeError::UnpinnedSandbox)?;
    Ok((Path::new(&entry[..separator.max(1)]), true))
}

#[cfg(unix)]
fn resolve_write_grant(path: &Path) -> io::Result<PathBuf> {
    match fs::canonicalize(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // Resolve aliases in the existing prefix of a grant that may be created later.
            match fs::symlink_metadata(path) {
                Err(missing) if missing.kind() == io::ErrorKind::NotFound => {
                    let parent = path.parent().ok_or(error)?;
                    let name = path.file_name().ok_or(missing)?;
                    Ok(resolve_write_grant(parent)?.join(name))
                }
                _ => Err(error),
            }
        }
        resolved => resolved,
    }
}

#[cfg(unix)]
fn verify_install_tree(root: &Path) -> io::Result<()> {
    if fs::canonicalize(root)?.as_os_str() != root.as_os_str() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "noncanonical sandbox installation",
        ));
    }
    let mut directories = vec![root.to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                directories.push(entry.path());
            } else if kind.is_symlink() {
                if !fs::canonicalize(entry.path())?.starts_with(root) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "sandbox installation link leaves its root",
                    ));
                }
            } else if !kind.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "unsupported entry in sandbox installation",
                ));
            }
        }
    }
    Ok(())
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
    if before.wrapper != after.wrapper
        || before.runner != after.runner
        || before.runtime_manifest != after.runtime_manifest
    {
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
    if !cfg!(target_os = "macos") || !matches!(prepared.sandbox.policy, SandboxPolicy::Enabled(_)) {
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
