use std::ffi::{OsStr, OsString};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use gobby_core::acp::{SandboxOptions, SandboxPrepare, SandboxRequest};
use gobby_core::child::{EnvPolicy, ProviderEnvironment, compose_env};
use gobby_core::host_usage::file_identity;
use serde_json::Value;

use super::super::launch::{
    AgyExecutableIdentity, AgyLaunchBinding, ProviderLaunch, SandboxPolicy, hook_environment_hash,
    hook_registration_hash, sandbox_policy_hash,
};
use crate::ws_turn::TurnIdentity;

const REMOVED_ENV: &[&str] = &["GOBBY_HOOKS_DISABLED", "GOBBY_AGENT_API_TOKEN"];

/// Owned launch inputs for a dormant AGY provider host.
pub struct LaunchConfig {
    pub executable: PathBuf,
    pub environment: ProviderEnvironment,
    pub sandbox: Option<SandboxPrepare>,
    pub watchdog_executable: PathBuf,
}

pub(super) struct Prepared {
    pub(super) program: OsString,
    pub(super) args: Vec<OsString>,
    pub(super) cwd: PathBuf,
    pub(super) environment: ProviderEnvironment,
    pub(super) cleanup: SandboxCleanup,
}

#[derive(Default)]
pub(super) struct SandboxCleanup(Option<Box<dyn FnOnce() + Send>>);

impl Drop for SandboxCleanup {
    fn drop(&mut self) {
        if let Some(cleanup) = self.0.take() {
            cleanup();
        }
    }
}

impl LaunchConfig {
    pub(super) async fn prepare(
        &self,
        target: &TurnIdentity,
        launch: &mut ProviderLaunch,
        resume_id: Option<&str>,
    ) -> Option<Prepared> {
        let proof = launch.agy_hook_proof.take()?;
        let executable = canonical_absolute(&self.executable).await?;
        let cwd = canonical_absolute(&launch.cwd).await?;
        if !tokio::fs::metadata(&cwd).await.ok()?.is_dir() {
            return None;
        }
        let mut argv = arguments(&executable, &cwd, launch, resume_id)?;
        let markers = ProviderEnvironment::from([
            ("GOBBY_WEB_CHAT_CHILD".into(), "1".into()),
            ("GOBBY_SESSION_ID".into(), target.session_id.clone().into()),
            ("GOBBY_PROJECT_ID".into(), target.project_id.clone().into()),
        ]);
        let mut environment = with_overlay(&self.environment, markers.clone());
        let mut cleanup = SandboxCleanup::default();
        if let SandboxPolicy::Enabled(policy) = &launch.sandbox.policy {
            let prepare = self.sandbox.as_ref()?;
            argv.push("--sandbox=false".into());
            let sandbox = prepare(SandboxRequest {
                options: SandboxOptions {
                    policy: policy.clone(),
                    run_id: Some(target.session_id.clone()),
                },
                provider: "agy".into(),
                workspace: cwd.clone(),
                prompt_file: None,
                daemon_port: launch.daemon_port,
                websocket_port: launch.websocket_port,
                api_base: None,
                argv: argv.clone(),
                env: environment.clone(),
            })
            .await
            .ok()?;
            cleanup.0 = Some(sandbox.cleanup);
            let wrapper = canonical_absolute(Path::new(sandbox.argv.first()?)).await?;
            if wrapper == executable || !sandbox.argv.ends_with(&argv) {
                return None;
            }
            argv = sandbox.argv;
            argv[0] = wrapper.into_os_string();
            environment = with_overlay(&environment, sandbox.environment_overlay);
            environment = with_overlay(&environment, markers);
        }
        let registration = hook_registration(&environment).await?;
        let binding = AgyLaunchBinding {
            provider: "agy".into(),
            target: target.clone(),
            executable_identity: executable_identity(&executable).await?,
            executable,
            cwd: cwd.clone(),
            hook_registration: hook_registration_hash(&registration),
            hook_environment: hook_environment_hash(&environment),
            sandbox_policy: sandbox_policy_hash(&launch.sandbox),
        };
        if !proof.matches(&binding) {
            return None;
        }
        let mut argv = argv.into_iter();
        Some(Prepared {
            program: argv.next()?,
            args: argv.collect(),
            cwd,
            environment,
            cleanup,
        })
    }
}

fn with_overlay(base: &ProviderEnvironment, overlay: ProviderEnvironment) -> ProviderEnvironment {
    compose_env(
        base,
        &EnvPolicy::Inherit {
            remove: REMOVED_ENV,
            overlay,
        },
    )
}

async fn canonical_absolute(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    tokio::fs::canonicalize(path).await.ok()
}

async fn executable_identity(path: &Path) -> Option<AgyExecutableIdentity> {
    let metadata = tokio::fs::metadata(path).await.ok()?;
    if !metadata.is_file() {
        return None;
    }
    let (volume, file) = file_identity(path)?;
    Some(AgyExecutableIdentity {
        volume,
        file,
        size: metadata.len(),
        modified: metadata.modified().ok()?,
    })
}

async fn hook_registration(environment: &ProviderEnvironment) -> Option<Vec<u8>> {
    let home = Path::new(environment.get(OsStr::new("HOME"))?);
    if !home.is_absolute() {
        return None;
    }
    let profile = home.join(".gemini").join("config");
    match tokio::fs::read(profile.join("settings.json")).await {
        Ok(settings) => {
            let settings = serde_json::from_slice::<Value>(&settings).ok()?;
            if settings
                .get("disableSlashCommands")
                .and_then(Value::as_bool)
                == Some(true)
            {
                return None;
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    tokio::fs::read(profile.join("hooks.json")).await.ok()
}

fn arguments(
    executable: &Path,
    cwd: &Path,
    launch: &ProviderLaunch,
    resume_id: Option<&str>,
) -> Option<Vec<OsString>> {
    let mut argv = [
        executable.as_os_str(),
        OsStr::new("--input-format"),
        OsStr::new("stream-json"),
        OsStr::new("--output-format"),
        OsStr::new("stream-json"),
        OsStr::new("--disable-slash-commands"),
        OsStr::new("--dangerously-skip-permissions"),
        OsStr::new("--add-dir"),
        cwd.as_os_str(),
        OsStr::new("--print-timeout"),
        OsStr::new("2562047h"),
    ]
    .map(OsStr::to_os_string)
    .to_vec();
    for (flag, value) in [
        ("--model", launch.model.as_deref()),
        ("--effort", launch.reasoning_effort.as_deref()),
        ("--conversation", resume_id),
    ] {
        if let Some(value) = value {
            if !valid_value(value) {
                return None;
            }
            if flag != "--effort" || value != "auto" {
                argv.extend([flag.into(), value.into()]);
            }
        }
    }
    Some(argv)
}

pub(super) fn valid_value(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty() && !trimmed.starts_with('-') && !value.contains('\0')
}
