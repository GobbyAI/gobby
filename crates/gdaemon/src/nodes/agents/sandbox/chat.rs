//! Daemon-owned sandbox preparation for chat provider processes.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_core::acp::{
    CallbackError, ChildEnvironment, SandboxLaunch, SandboxPrepare, SandboxRequest,
};
use serde_json::Value;
use uuid::Uuid;

use super::{PolicyInputs, operator_bootstrap_path, paths, reaper::SandboxReaper, runtime};
use crate::node_commands::Sandbox;

#[cfg(test)]
#[path = "chat_tests.rs"]
mod tests;

pub const UNAVAILABLE: &str = "Chat sandbox policy is unavailable";

/// Trusted daemon paths used for each provider's sandbox.
pub struct ChatSandbox {
    pub home: PathBuf,
    pub gobby_home: PathBuf,
    pub build_root: PathBuf,
    pub credential_authority_roots: Vec<PathBuf>,
    #[cfg(test)]
    fixture_installation: Option<runtime::SrtInstallation>,
}

struct Run {
    reaper: SandboxReaper,
    id: String,
}

impl Drop for Run {
    fn drop(&mut self) {
        if self.reaper.reap_roots(&self.id).is_err() {
            tracing::warn!(target: "gobby.chat", "Chat sandbox cleanup failed");
        }
    }
}

impl ChatSandbox {
    pub fn new(
        home: PathBuf,
        gobby_home: PathBuf,
        build_root: PathBuf,
        credential_authority_roots: Vec<PathBuf>,
    ) -> Self {
        Self {
            home,
            gobby_home,
            build_root,
            credential_authority_roots,
            #[cfg(test)]
            fixture_installation: None,
        }
    }

    pub fn prepare(self: &Arc<Self>) -> SandboxPrepare {
        let sandbox = self.clone();
        Arc::new(move |request| {
            let sandbox = sandbox.clone();
            Box::pin(async move {
                tokio::task::spawn_blocking(move || sandbox.wrap(request))
                    .await
                    .map_err(|_| unavailable())?
            })
        })
    }

    fn wrap(&self, request: SandboxRequest) -> Result<SandboxLaunch, CallbackError> {
        let (mut inputs, run) = self.inputs(&request)?;
        let endpoint_host = request.api_base.as_deref().map(endpoint_host).transpose()?;
        if request.provider == "claude" {
            inputs
                .sandbox
                .extra_deny_write_paths
                .extend(paths::sensitive_roots(
                    &inputs.gobby_home,
                    &inputs.home,
                    &inputs.env,
                    &inputs.credential_authority_roots,
                    inputs.operator_bootstrap.as_deref(),
                ));
        }
        let prompt = request
            .prompt_file
            .as_deref()
            .unwrap_or_else(|| Path::new(""));
        let installation = self.installation()?;
        let prepared = runtime::prepare_launch_assets_with_endpoint(
            &inputs,
            prompt,
            &installation,
            endpoint_host.as_deref(),
        )
        .map_err(|_| unavailable())?;
        let mut env = inputs.env.clone();
        env.extend(prepared.env.clone());
        runtime::preflight(&prepared, &inputs.workspace, &env).map_err(|_| unavailable())?;
        let mut argv: Vec<String> = request
            .argv
            .iter()
            .map(|arg| utf8(arg).map(str::to_owned))
            .collect::<Result<_, _>>()?;
        argv.splice(1..1, prepared.provider_args.iter().cloned());
        Ok(SandboxLaunch {
            argv: prepared.wrap(&argv).into_iter().map(Into::into).collect(),
            environment_overlay: environment_additions(prepared.env, &inputs.env),
            cleanup: Box::new(move || drop(run)),
        })
    }

    fn installation(&self) -> Result<runtime::SrtInstallation, CallbackError> {
        #[cfg(test)]
        if let Some(installation) = &self.fixture_installation {
            return Ok(installation.clone());
        }
        runtime::verify_srt_installation(&self.gobby_home).map_err(|_| unavailable())
    }

    fn inputs(&self, request: &SandboxRequest) -> Result<(PolicyInputs, Run), CallbackError> {
        let sandbox = checked_policy(&request.options.policy)?;
        if !request.workspace.is_absolute() || !request.workspace.is_dir() {
            return Err(unavailable());
        }
        let executable = PathBuf::from(request.argv.first().ok_or_else(unavailable)?);
        if !executable.is_absolute() {
            return Err(unavailable());
        }
        let mut env = BTreeMap::new();
        for (name, value) in &request.env {
            env.insert(utf8(name)?.to_owned(), utf8(value)?.to_owned());
        }
        // The chat prepares its own run. A managed terminal's bootstrap is never its root.
        env.remove("GOBBY_MANAGED_EXECUTION_BOOTSTRAP");
        let run = Run {
            reaper: SandboxReaper::new(self.gobby_home.clone(), &env),
            id: Uuid::new_v4().to_string(),
        };
        let project_id = env.get("GOBBY_PROJECT_ID").cloned().unwrap_or_default();
        let inputs = PolicyInputs {
            project_name: project_id.clone(),
            provider: request.provider.clone(),
            sandbox,
            source_root: request.workspace.clone(),
            project_id,
            session_id: env.get("GOBBY_SESSION_ID").cloned().unwrap_or_default(),
            workspace: request.workspace.clone(),
            home: self.home.clone(),
            gobby_home: self.gobby_home.clone(),
            build_root: self.build_root.clone(),
            credential_authority_roots: self.credential_authority_roots.clone(),
            operator_bootstrap: operator_bootstrap_path().map_err(|_| unavailable())?,
            env,
            // The Chat request carries a composed environment with no separate overrides.
            explicit_provider_controls: BTreeMap::new(),
            provider_executable: Some(executable),
            allow_run_unix_sockets: false,
            daemon_port: request.daemon_port,
            websocket_port: request.websocket_port,
            run_id: run.id.clone(),
            prewarm_pre_commit_store: false,
            platform: if cfg!(target_os = "macos") {
                "darwin".into()
            } else {
                std::env::consts::OS.into()
            },
            darwin_user_dirs: None,
            definition: None,
            session_seq: None,
            epic_seq: None,
            persistent_workspace: false,
            read_all_agent_workspaces: false,
            predecessor_workspace_folders: Vec::new(),
            // A chat's endpoint host replaces the provider's own hosts in `wrap`.
            endpoint_host: None,
        };
        Ok((inputs, run))
    }
}

pub(crate) fn checked_policy(value: &Value) -> Result<Sandbox, CallbackError> {
    let policy: Sandbox = serde_json::from_value(value.clone()).map_err(|_| unavailable())?;
    runtime::require_managed_srt(&policy).map_err(|_| unavailable())?;
    if policy.allow_network
        || policy
            .allowed_domains
            .iter()
            .any(|domain| domain.trim() == "*")
    {
        return Err(unavailable());
    }
    Ok(policy)
}

fn endpoint_host(base: &str) -> Result<String, CallbackError> {
    let uri: http::Uri = base.parse().map_err(|_| unavailable())?;
    if !matches!(uri.scheme_str(), Some("http" | "https")) {
        return Err(unavailable());
    }
    let host = uri
        .host()
        .filter(|host| !host.contains('*'))
        .ok_or_else(unavailable)?;
    Ok(host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase())
}

fn environment_additions(
    env: BTreeMap<String, String>,
    original: &BTreeMap<String, String>,
) -> ChildEnvironment {
    env.into_iter()
        .filter(|(name, value)| original.get(name) != Some(value))
        .map(|(name, value)| (name.into(), value.into()))
        .collect()
}

fn utf8(value: &OsStr) -> Result<&str, CallbackError> {
    value.to_str().ok_or_else(unavailable)
}

fn unavailable() -> CallbackError {
    CallbackError(UNAVAILABLE.into())
}
