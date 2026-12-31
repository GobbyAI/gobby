use std::ffi::{OsStr, OsString};

use std::path::PathBuf;

use crate::acp::diagnostics::credential_values;
use crate::acp::launch::{
    AGENT_TOKEN, SandboxCleanup, env_get, remove_key, resolve_executable, set_key,
};
use crate::acp::{ChildEnvironment, ClientError, SandboxLaunch};

use super::CodexLaunchOptions;

pub(super) struct LaunchCommand {
    pub(super) argv: Vec<OsString>,
    pub(super) env: ChildEnvironment,
    pub(super) cwd: PathBuf,
    pub(super) credentials: Vec<String>,
    pub(super) cleanup: SandboxCleanup,
    pub(super) experimental_api: bool,
}

impl CodexLaunchOptions {
    /// Complete unwrapped app-server command for a sandbox preparation request.
    pub fn app_server_argv(&self) -> Vec<OsString> {
        let program = Some(self.command.as_os_str())
            .filter(|program| !program.is_empty())
            .unwrap_or(OsStr::new("codex"));
        let cwd = std::env::current_dir().unwrap_or_default();
        let path =
            env_get(&self.env_overrides, "PATH").or_else(|| env_get(&self.parent_env, "PATH"));
        let mut argv = vec![resolve_executable(program, &cwd, path)];
        argv.extend(self.global_args.iter().cloned());
        argv.push("app-server".into());
        for (flag, values) in [
            ("-c", &self.config_overrides),
            ("--enable", &self.enabled_features),
            ("--disable", &self.disabled_features),
        ] {
            for value in values {
                argv.push(flag.into());
                argv.push(value.clone());
            }
        }
        argv
    }

    pub(super) fn into_launch_command(mut self) -> Result<LaunchCommand, ClientError> {
        let (mut argv, overlay, cleanup) = match self.prepared_launch.take() {
            Some(SandboxLaunch {
                argv,
                environment_overlay,
                cleanup,
            }) => (argv, environment_overlay, SandboxCleanup(Some(cleanup))),
            None => (
                self.app_server_argv(),
                Default::default(),
                SandboxCleanup::default(),
            ),
        };
        let mut env = self.parent_env;
        for (key, value) in self.env_overrides.into_iter().chain(overlay) {
            set_key(&mut env, key, value);
        }
        let program = argv
            .first_mut()
            .filter(|program| !program.is_empty())
            .ok_or_else(|| {
                ClientError::Refused("Codex sandbox returned an empty command".into())
            })?;
        // Collect the token before filtering it from the child environment.
        let credentials = credential_values(&env);
        remove_key(&mut env, AGENT_TOKEN);
        set_key(&mut env, "GOBBY_HOOKS_DISABLED".into(), "1".into());
        let cwd = std::env::current_dir().unwrap_or_default();
        *program = resolve_executable(program, &cwd, env_get(&env, "PATH"));
        Ok(LaunchCommand {
            argv,
            env,
            cwd,
            credentials,
            cleanup,
            experimental_api: self.experimental_api,
        })
    }
}
