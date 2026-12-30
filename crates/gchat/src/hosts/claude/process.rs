//! One Claude process: the checks before it starts, its private prompt file and its options.
use std::fs::{self, DirBuilder, OpenOptions};
use std::future::Future;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use gobby_core::acp::claude::{
    ClaudeCallbacks, ClaudeClient, ClaudeControlCallback, ClaudeInitialization, ClaudeLaunchOptions,
};
use gobby_core::acp::{ClientError, SandboxOptions, SandboxRequest, SessionId};
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex, RwLock};
use uuid::Uuid;

use super::ports::{ClaudeProcess, SandboxLists};
use crate::hosts::launch::{ProviderLaunch, SandboxPolicy};
use crate::turn_output::TurnStreamError;
use crate::ws_config::ChatMode;

/// Longer than the 600 seconds a user has for a decision.
const HOOK_TIMEOUT_SECONDS: u32 = 660;
const HOOKS: [&str; 5] = [
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "PreCompact",
    "Stop",
];

pub(super) struct Process {
    /// Only sending a prompt needs the write lock.
    pub client: RwLock<ClaudeClient>,
    /// The CLI's permission mode. `None` when the CLI may have changed it by itself.
    pub mode: Mutex<Option<&'static str>>,
    pub current_branch: Option<String>,
    pub worktree_path: Option<String>,
    // Dropped after the client, so the file never goes before its process.
    _prompt: PromptFile,
}

pub(super) enum StartError {
    Failed(TurnStreamError),
    ResumeUnconfirmed(TurnStreamError),
}

impl StartError {
    pub(super) fn initialize(error: ClientError, resuming: bool) -> Self {
        let stream = failure(&error);
        if resuming
            && matches!(
                error,
                ClientError::UnexpectedEof(_) | ClientError::Protocol { .. } | ClientError::Io(_)
            )
        {
            Self::ResumeUnconfirmed(stream)
        } else {
            Self::Failed(stream)
        }
    }

    pub(super) fn into_stream(self) -> TurnStreamError {
        match self {
            Self::Failed(error) | Self::ResumeUnconfirmed(error) => error,
        }
    }
}

impl Process {
    /// Prepare a launch whose spawn can be joined by the chat after cancellation.
    pub async fn prepare(
        inputs: ClaudeProcess,
        chat: &super::Chat,
        launch: &ProviderLaunch,
        control: ClaudeControlCallback,
    ) -> Result<
        impl Future<Output = Result<(Self, ClaudeInitialization), StartError>> + Send + use<>,
        StartError,
    > {
        let internal = || StartError::Failed(TurnStreamError::Internal);
        let mut sandboxed_by_settings = false;
        let settings = match &inputs.settings {
            Some(file) => {
                let text = fs::read(file).map_err(|_| internal())?;
                let checked: Value = serde_json::from_slice(&text).map_err(|_| internal())?;
                if !allows_nothing(&checked) {
                    return Err(internal());
                }
                // The check permits this key only with the sandbox switched on.
                if let Some(sandbox) = checked.get("sandbox") {
                    let lists = inputs.sandbox_lists.as_ref().ok_or_else(internal)?;
                    if !confines(sandbox, lists) {
                        return Err(internal());
                    }
                    sandboxed_by_settings = true;
                }
                // The CLI also takes JSON here. It gets the checked value, never the file,
                // which could change before the CLI reads it.
                Some(PathBuf::from(checked.to_string()))
            }
            None => None,
        };
        let prompt = PromptFile::create(&inputs.system_prompt).map_err(|_| internal())?;
        let prepared_launch = match &launch.sandbox.policy {
            SandboxPolicy::Disabled => None,
            SandboxPolicy::Enabled(policy) => {
                let prepare = inputs.sandbox_prepare.as_ref().ok_or_else(internal)?;
                let mut env = inputs.parent_env.clone();
                env.extend(inputs.env_overrides.clone());
                env.extend(inputs.required_env.clone());
                let argv = vec![inputs.cli_path.clone().into()];
                let request = SandboxRequest {
                    options: SandboxOptions {
                        policy: policy.clone(),
                        run_id: Some(chat.target.session_id.clone()),
                    },
                    provider: "claude".into(),
                    workspace: launch.cwd.clone(),
                    prompt_file: Some(prompt.path()),
                    daemon_port: launch.daemon_port,
                    websocket_port: launch.websocket_port,
                    api_base: None,
                    argv: argv.clone(),
                    env,
                };
                let prepared = chat
                    .unless_stopped(prepare(request))
                    .await
                    .ok_or_else(internal)?
                    .map_err(|_| internal())?;
                if prepared.argv == argv && !sandboxed_by_settings {
                    // Nothing would confine the process.
                    (prepared.cleanup)();
                    return Err(internal());
                }
                Some(prepared)
            }
        };
        if chat.is_stopped() {
            if let Some(prepared) = prepared_launch {
                (prepared.cleanup)();
            }
            return Err(internal());
        }
        let hooks: Map<String, Value> = HOOKS
            .iter()
            .map(|name| {
                let matcher = json!({
                    "matcher": null, "hookCallbackIds": [name], "timeout": HOOK_TIMEOUT_SECONDS,
                });
                ((*name).to_owned(), json!([matcher]))
            })
            .collect();
        let prompt_file = prepared_launch
            .as_ref()
            .and_then(|prepared| {
                prepared
                    .environment_overlay
                    .get(std::ffi::OsStr::new("GOBBY_PROMPT_FILE"))
            })
            .map_or_else(|| prompt.path(), PathBuf::from);
        let options = ClaudeLaunchOptions {
            cli_path: Some(inputs.cli_path),
            cwd: launch.cwd.clone(),
            prepared_launch,
            parent_env: inputs.parent_env,
            env_overrides: inputs.env_overrides,
            required_env: inputs.required_env,
            model: inputs.model.map(|model| model.name),
            effort: launch.reasoning_effort.clone(),
            system_prompt_file: Some(prompt_file),
            permission_mode: Some(permission_mode(launch.permission_mode).into()),
            mcp_servers: Some(inputs.mcp_servers),
            strict_mcp_config: true,
            settings,
            hooks: Some(Value::Object(hooks)),
            resume: launch.provider_resume_id.clone().map(SessionId),
            continue_conversation: launch.provider_resume_id.is_some(),
            include_partial_messages: true,
            ..ClaudeLaunchOptions::default()
        };
        let callbacks = ClaudeCallbacks {
            control: Some(control),
        };
        let mode = permission_mode(launch.permission_mode);
        Ok(async move {
            let (client, initialize) =
                ClaudeClient::spawn_supervised(options, callbacks, &inputs.supervisor)
                    .await
                    .map_err(|error| StartError::Failed(failure(&error)))?;
            Ok((
                Self {
                    client: RwLock::new(client),
                    mode: Mutex::new(Some(mode)),
                    current_branch: inputs.current_branch,
                    worktree_path: inputs.worktree_path,
                    _prompt: prompt,
                },
                initialize,
            ))
        })
    }
}

/// The error's text can hold provider output, so only its kind is kept.
pub(super) fn failure(error: &ClientError) -> TurnStreamError {
    TurnStreamError::classify(
        None,
        matches!(error, ClientError::Timeout(_)),
        matches!(error, ClientError::Io(_) | ClientError::UnexpectedEof(_)),
    )
}

/// Never a mode in which the CLI allows a tool without asking.
pub(super) fn permission_mode(mode: ChatMode) -> &'static str {
    match mode {
        ChatMode::Plan => "plan",
        ChatMode::Normal | ChatMode::Bypass => "default",
    }
}

/// Whether every entry of an object is permitted. Anything but an object is not.
fn all(object: &Value, permitted: impl Fn(&str, &Value) -> bool) -> bool {
    object
        .as_object()
        .is_some_and(|entries| entries.iter().all(|(key, value)| permitted(key, value)))
}

/// Whether the settings leave every tool decision and every hook to the host. Only the keys
/// that Gobby's renderer writes are permitted, so a key the host does not know is refused.
fn allows_nothing(settings: &Value) -> bool {
    let empty = |list: &Value| list.as_array().is_some_and(Vec::is_empty);
    let texts = |list: &Value| {
        list.as_array()
            .is_some_and(|items| items.iter().all(Value::is_string))
    };
    let network = |key: &str, value: &Value| match key {
        "allowUnixSockets" => empty(value),
        "allowAllUnixSockets" => *value == false,
        "allowLocalBinding" => value.is_boolean(),
        "allowedDomains" => texts(value),
        _ => false,
    };
    let sandbox = |key: &str, value: &Value| match key {
        "enabled" => *value == true,
        "autoAllowBashIfSandboxed" | "allowUnsandboxedCommands" | "enableWeakerNestedSandbox" => {
            *value == false
        }
        "excludedCommands" => empty(value),
        "network" => all(value, network),
        "filesystem" => all(value, |key, value| {
            matches!(key, "denyRead" | "denyWrite" | "allowWrite") && texts(value)
        }),
        _ => false,
    };
    // Unset, the CLI may allow Bash inside its sandbox, or run a command outside it.
    let required = [
        "enabled",
        "autoAllowBashIfSandboxed",
        "allowUnsandboxedCommands",
    ];
    all(settings, |key, value| match key {
        "allowManagedPermissionRulesOnly" => *value == true,
        "hooks" => all(value, |_, hooks| empty(hooks)),
        "permissions" => all(value, |key, rules| match key {
            "allow" => empty(rules),
            "deny" | "ask" => texts(rules),
            _ => false,
        }),
        "sandbox" => required.iter().all(|key| value.get(key).is_some()) && all(value, sandbox),
        _ => false,
    })
}

/// Whether the sandbox holds exactly the lists Gobby resolved, and those protect something.
fn confines(sandbox: &Value, lists: &SandboxLists) -> bool {
    let files = &sandbox["filesystem"];
    !lists.deny_read.is_empty()
        && !lists.deny_write.is_empty()
        && lists.allow_write.iter().all(|path| is_below_root(path))
        && !lists.allowed_domains.iter().any(|domain| domain == "*")
        && files["denyRead"] == json!(lists.deny_read)
        && files["denyWrite"] == json!(lists.deny_write)
        && files.get("allowWrite").map_or_else(
            || lists.allow_write.is_empty(),
            |grants| *grants == json!(lists.allow_write),
        )
        && sandbox["network"]["allowedDomains"] == json!(lists.allowed_domains)
}

/// Whether the path or pattern is absolute and names something below the root.
fn is_below_root(path: &str) -> bool {
    let mut depth = 0_usize;
    for part in path.split('/') {
        match part {
            ".." => depth = depth.saturating_sub(1),
            "." => {}
            part if part.chars().all(|c| c == '*') => {}
            _ => depth += 1,
        }
    }
    Path::new(path).is_absolute() && depth > 0
}

/// The system prompt in a directory only this user can open, removed on drop.
struct PromptFile {
    directory: PathBuf,
}

impl PromptFile {
    fn create(text: &str) -> io::Result<Self> {
        let directory = std::env::temp_dir().join(format!("gobby-claude-{}", Uuid::new_v4()));
        let mut builder = DirBuilder::new();
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
            builder.mode(0o700);
            options.mode(0o600);
        }
        builder.create(&directory)?;
        let file = Self { directory };
        options.open(file.path())?.write_all(text.as_bytes())?;
        Ok(file)
    }

    fn path(&self) -> PathBuf {
        self.directory.join("system-prompt.txt")
    }
}

impl Drop for PromptFile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}
