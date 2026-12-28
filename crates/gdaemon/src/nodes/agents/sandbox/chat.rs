//! Daemon-owned sandbox preparation for chat provider processes.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_chat::hosts::claude::ports::SandboxLists;
use gobby_core::acp::{
    CallbackError, ChildEnvironment, SandboxLaunch, SandboxPrepare, SandboxRequest,
};
use serde_json::json;
use uuid::Uuid;

use super::{
    PolicyInputs, caches, compile_policy, operator_bootstrap_path, paths, reaper::SandboxReaper,
    runtime,
};
use crate::node_commands::{Sandbox, SandboxBackend};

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

pub(crate) struct ClaudeSettings {
    pub path: PathBuf,
    pub lists: SandboxLists,
    pub prepare: SandboxPrepare,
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
        let (inputs, run) = self.inputs(&request)?;
        let prompt = request
            .prompt_file
            .as_deref()
            .unwrap_or_else(|| Path::new(""));
        let prepared = runtime::prepare_launch(&inputs, prompt).map_err(|_| unavailable())?;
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

    /// Compile the same checked paths the managed wrapper uses. Claude's native settings use
    /// the whole deny lists and leave its socket allowance empty.
    pub(crate) fn claude_settings(
        &self,
        request: SandboxRequest,
    ) -> Result<Option<ClaudeSettings>, CallbackError> {
        let (inputs, run) = self.inputs(&request)?;
        if inputs.sandbox.allow_network {
            return Err(unavailable());
        }
        if !inputs.sandbox.denied_domains.is_empty()
            || !inputs.sandbox.allow_unix_sockets.is_empty()
        {
            return if inputs.sandbox.backend == SandboxBackend::Srt {
                Ok(None)
            } else {
                Err(unavailable())
            };
        }
        let layout = caches::run_layout(&inputs, &inputs.env).map_err(|_| unavailable())?;
        runtime::create_run_directories(&layout, &layout.root.join("assets"))
            .map_err(|_| unavailable())?;
        let compiled = compile_policy(&inputs, &[], &[]).map_err(|_| unavailable())?;
        let protected = paths::sensitive_roots(
            &inputs.gobby_home,
            &inputs.home,
            &compiled.env,
            &inputs.credential_authority_roots,
            inputs.operator_bootstrap.as_deref(),
        );
        let lists = SandboxLists {
            deny_read: compiled.resolved.deny_read_paths,
            deny_write: paths::dedupe(
                compiled
                    .resolved
                    .deny_write_paths
                    .into_iter()
                    .chain(protected),
            ),
            allow_write: compiled.resolved.write_paths,
            allowed_domains: compiled.resolved.allowed_domains,
        };
        let document = json!({
            "allowManagedPermissionRulesOnly": true,
            "sandbox": {
                "enabled": true,
                "autoAllowBashIfSandboxed": false,
                "allowUnsandboxedCommands": false,
                "network": {"allowedDomains": lists.allowed_domains, "allowUnixSockets": []},
                "filesystem": {
                    "denyRead": lists.deny_read,
                    "denyWrite": lists.deny_write,
                    "allowWrite": lists.allow_write,
                },
            },
        });
        let mut settings = tempfile::Builder::new()
            .prefix("claude-chat-")
            .suffix(".json")
            .tempfile_in(&self.gobby_home)
            .map_err(|_| unavailable())?;
        serde_json::to_writer(settings.as_file_mut(), &document).map_err(|_| unavailable())?;
        settings.flush().map_err(|_| unavailable())?;
        let path = settings.path().to_owned();
        let owned = Arc::new((run, settings));
        let additions = environment_additions(compiled.env, &inputs.env);
        let prepare: SandboxPrepare = Arc::new(move |request| {
            let owned = owned.clone();
            let environment_overlay = additions.clone();
            Box::pin(async move {
                Ok(SandboxLaunch {
                    argv: request.argv,
                    environment_overlay,
                    cleanup: Box::new(move || drop(owned)),
                })
            })
        });
        Ok(Some(ClaudeSettings {
            path,
            lists,
            prepare,
        }))
    }

    fn inputs(&self, request: &SandboxRequest) -> Result<(PolicyInputs, Run), CallbackError> {
        let sandbox: Sandbox =
            serde_json::from_value(request.options.policy.clone()).map_err(|_| unavailable())?;
        if !sandbox.enabled || !request.workspace.is_absolute() || !request.workspace.is_dir() {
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
        };
        Ok((inputs, run))
    }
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
