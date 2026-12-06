//! Provider argv, environment and sandbox composition.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use super::filesystem::lexical_normalize;
use super::{AcpCallbacks, AcpLaunchOptions, ChildEnvironment, ClientError, SandboxRequest};

pub(crate) const AGENT_TOKEN: &str = "GOBBY_AGENT_API_TOKEN";
/// Pane identity the daemon's own environment may carry (`agents/constants.py:39-47`).
pub(crate) const IDENTITY_KEYS: [&str; 7] = [
    "GOBBY_TERMINAL_ID",
    "GOBBY_NODE_ID",
    "GOBBY_NODE_REF",
    "GOBBY_WORKSPACE_ID",
    "GOBBY_TAB_ID",
    "GOBBY_PANE_ID",
    "GOBBY_PANE_REF",
];
const SANDBOX_DAEMON_PORT: u16 = 60887;
const SANDBOX_WEBSOCKET_PORT: u16 = 60888;

/// Environment keys compare case-insensitively on Windows and exactly elsewhere.
pub(crate) fn env_key_eq(left: &OsStr, right: &OsStr) -> bool {
    if cfg!(windows) {
        left.to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy())
    } else {
        left == right
    }
}

pub(crate) fn remove_key(env: &mut ChildEnvironment, key: &str) {
    env.retain(|name, _| !env_key_eq(name, OsStr::new(key)));
}

pub(crate) fn set_key(env: &mut ChildEnvironment, key: OsString, value: OsString) {
    env.retain(|name, _| !env_key_eq(name, &key));
    env.insert(key, value);
}

pub(crate) fn env_get<'a>(env: &'a ChildEnvironment, key: &str) -> Option<&'a OsStr> {
    env.iter()
        .find(|(name, _)| env_key_eq(name, OsStr::new(key)))
        .map(|(_, value)| value.as_os_str())
}

/// Base minus the daemon token and pane identity, then overrides, then required
/// entries, then the forced child markers.
pub(crate) fn compose_env(options: &AcpLaunchOptions) -> ChildEnvironment {
    let mut env = options.base_env.clone();
    for key in IDENTITY_KEYS.iter().chain([&AGENT_TOKEN]) {
        remove_key(&mut env, key);
    }
    for (key, value) in options.env_overrides.iter().chain(&options.required_env) {
        set_key(&mut env, key.clone(), value.clone());
    }
    force_child_markers(&mut env);
    env
}

/// Mark the provider as a Gobby child, so that installed hooks stay off in it.
fn force_child_markers(env: &mut ChildEnvironment) {
    set_key(env, "GOBBY_HOOKS_DISABLED".into(), "1".into());
    set_key(env, "GOBBY_ACP_CHILD".into(), "1".into());
}

/// Absolute stays; a relative name with a separator joins `cwd` lexically; a bare
/// name takes the first executable file on `path`. Unresolved names stay bare.
pub(crate) fn resolve_executable(program: &OsStr, cwd: &Path, path: Option<&OsStr>) -> OsString {
    let candidate = Path::new(program);
    if candidate.is_absolute() {
        return program.to_owned();
    }
    if candidate.components().count() > 1 {
        return lexical_normalize(&cwd.join(candidate)).into_os_string();
    }
    let extensions: Vec<String> = if cfg!(windows) {
        vec![String::new(), ".exe".into(), ".cmd".into(), ".bat".into()]
    } else {
        vec![String::new()]
    };
    for directory in path.map(std::env::split_paths).into_iter().flatten() {
        for extension in &extensions {
            let mut name = program.to_owned();
            name.push(extension);
            if let Ok(file) = std::path::absolute(directory.join(&name))
                && is_executable(&file)
            {
                return file.into_os_string();
            }
        }
    }
    program.to_owned()
}

#[cfg(all(test, unix))]
mod path_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn relative_path_hit_is_returned_as_the_absolute_executable_checked() {
        let lookup_cwd = std::env::current_dir().unwrap();
        let located = tempfile::tempdir_in(&lookup_cwd).unwrap();
        let child_cwd = tempfile::tempdir().unwrap();
        let program = OsStr::new("fixture-acp-program");
        let executable = located.path().join(program);
        std::fs::write(&executable, b"").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let relative_path = located.path().strip_prefix(&lookup_cwd).unwrap();

        assert_eq!(
            resolve_executable(program, child_cwd.path(), Some(relative_path.as_os_str())),
            executable.into_os_string()
        );
    }

    #[test]
    fn empty_path_entry_resolves_against_the_lookup_directory() {
        let lookup_cwd = std::env::current_dir().unwrap();
        let executable = tempfile::NamedTempFile::new_in(&lookup_cwd).unwrap();
        executable
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let child_cwd = tempfile::tempdir().unwrap();

        assert_eq!(
            resolve_executable(
                executable.path().file_name().unwrap(),
                child_cwd.path(),
                Some(OsStr::new("")),
            ),
            executable.path().as_os_str(),
        );
    }
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        metadata.is_file()
    }
}

/// `_build_launch_command`: Grok inserts model and effort before its final
/// transport argument; other providers append them.
pub(crate) fn build_argv(options: &AcpLaunchOptions) -> Result<Vec<OsString>, ClientError> {
    let executable = match &options.cli_path {
        Some(path) => path.clone().into_os_string(),
        None => {
            let found = resolve_executable(
                OsStr::new(&options.cli_name),
                &options.cwd,
                env_get(&options.base_env, "PATH"),
            );
            if !Path::new(&found).is_absolute() {
                return Err(ClientError::Launch(format!(
                    "{} CLI not found in PATH",
                    options.display_name
                )));
            }
            found
        }
    };
    let mut selection: Vec<OsString> = Vec::new();
    if let Some(model) = options.model.as_deref().filter(|model| !model.is_empty()) {
        selection.extend(["--model".into(), model.into()]);
    }
    let effort = options.reasoning_effort.as_deref();
    let grok = options.cli_name == "grok";
    if grok && let Some(effort) = effort.filter(|effort| !effort.is_empty() && *effort != "auto") {
        selection.extend(["--reasoning-effort".into(), effort.into()]);
    }
    let mut argv = vec![executable];
    match options.base_args.split_last() {
        Some((transport, leading)) if grok => {
            argv.extend(leading.iter().cloned());
            argv.extend(selection);
            argv.extend(options.extra_args.iter().cloned());
            argv.push(transport.clone());
        }
        _ => {
            argv.extend(options.base_args.iter().cloned());
            argv.extend(selection);
            argv.extend(options.extra_args.iter().cloned());
        }
    }
    Ok(argv)
}

/// The sandbox cleanup handle. It runs at most once: when called, or on drop, so
/// every early return and cancelled start between preparation and stop cleans up.
#[derive(Default)]
pub(crate) struct SandboxCleanup(pub(crate) Option<Box<dyn FnOnce() + Send>>);

impl SandboxCleanup {
    pub(crate) fn run(&mut self) {
        if let Some(cleanup) = self.0.take() {
            cleanup();
        }
    }
}

impl Drop for SandboxCleanup {
    fn drop(&mut self) {
        self.run();
    }
}

pub(crate) struct LaunchPlan {
    pub(crate) argv: Vec<OsString>,
    pub(crate) env: ChildEnvironment,
    pub(crate) sandbox_cleanup: SandboxCleanup,
}

/// Compose argv and environment, wrapping both through the sandbox when enabled.
/// The daemon token is stripped and the child markers are forced after every sandbox
/// merge.
pub(crate) async fn plan_launch(
    options: &AcpLaunchOptions,
    callbacks: &AcpCallbacks,
) -> Result<LaunchPlan, ClientError> {
    let mut argv = build_argv(options)?;
    let mut env = compose_env(options);
    let mut sandbox_cleanup = SandboxCleanup::default();
    if let Some(sandbox) = options
        .sandbox
        .as_ref()
        .filter(|sandbox| sandbox.policy.get("enabled") == Some(&serde_json::Value::Bool(true)))
    {
        let prepare = callbacks.sandbox_prepare.as_ref().ok_or_else(|| {
            ClientError::Refused(
                "sandbox is enabled but no sandbox preparation is available".into(),
            )
        })?;
        let request = SandboxRequest {
            options: super::SandboxOptions {
                policy: sandbox.policy.clone(),
                run_id: sandbox.run_id.clone(),
            },
            provider: options.cli_name.clone(),
            workspace: options.cwd.clone(),
            prompt_file: None,
            daemon_port: SANDBOX_DAEMON_PORT,
            websocket_port: SANDBOX_WEBSOCKET_PORT,
            api_base: None,
            argv: argv.clone(),
            env: env.clone(),
        };
        let launch = prepare(request)
            .await
            .map_err(|error| ClientError::Launch(format!("sandbox preparation failed: {error}")))?;
        argv = launch.argv;
        for (key, value) in launch.environment_overlay {
            set_key(&mut env, key, value);
        }
        remove_key(&mut env, AGENT_TOKEN);
        force_child_markers(&mut env);
        sandbox_cleanup = SandboxCleanup(Some(launch.cleanup));
    }
    if argv.is_empty() {
        return Err(ClientError::Launch("empty provider argv".into()));
    }
    argv[0] = resolve_executable(&argv[0], &options.cwd, env_get(&env, "PATH"));
    Ok(LaunchPlan {
        argv,
        env,
        sandbox_cleanup,
    })
}

/// The cwd the provider starts in, falling back to `.` as Python does.
pub(crate) fn provider_cwd(options: &AcpLaunchOptions) -> PathBuf {
    if options.cwd.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        options.cwd.clone()
    }
}

/// Starts the provider under the shared watchdog and keeps ACP's launch error wording.
#[cfg(any(unix, windows))]
pub(crate) async fn launch_supervised(
    command: &super::SupervisorCommand,
    argv: &[OsString],
    env: &ChildEnvironment,
    cwd: &Path,
) -> Result<crate::child::Supervised, ClientError> {
    use crate::child::LaunchError;
    crate::child::launch_watched(&command.executable, &command.dispatch_arg, argv, env, cwd)
        .await
        .map_err(|error| match error {
            LaunchError::Channel(error) => {
                ClientError::Launch(format!("ACP supervisor channel: {error}"))
            }
            LaunchError::Start(error) => {
                ClientError::Launch(format!("failed to start the ACP supervisor: {error}"))
            }
            LaunchError::Exchange(error) => {
                ClientError::Launch(format!("ACP supervisor exchange: {error}"))
            }
            LaunchError::Provider(error) => {
                ClientError::Launch(format!("failed to start the ACP provider: {error}"))
            }
            LaunchError::Exited => ClientError::Launch(
                "ACP supervisor exited before reporting the provider launch".into(),
            ),
            LaunchError::Refused => {
                ClientError::Refused("ACP supervisor channel was opened by another process".into())
            }
        })
}

/// Private host dispatch for the independent watchdog; see [`crate::child::watchdog_main`].
///
/// # Errors
///
/// Never; the watchdog reports every outcome, refusals included, as its exit status.
pub fn supervisor_main(endpoint: &OsStr) -> Result<i32, ClientError> {
    Ok(crate::child::watchdog_main(endpoint))
}
