//! One-shot `codex exec` calls against a Responses endpoint: a port of
//! `gobby.ai.codex_endpoint` and of the Codex CLI text-generation adapter.

#[cfg(unix)]
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::File,
    io::{Read, Seek, Write},
    os::unix::{fs::PermissionsExt, process::ExitStatusExt},
    path::{Path, PathBuf},
    process::ExitStatus,
    time::Duration,
};

#[cfg(unix)]
use nix::{
    sys::signal::{Signal, kill, killpg},
    unistd::Pid,
};
#[cfg(unix)]
use tokio::{
    process::{Child, Command},
    runtime::Handle,
    sync::oneshot,
};

#[cfg(unix)]
use super::{Cleanup, Failure, Host, TEXT_PROMPT, TEXT_TOKEN};
use super::{ProbeEndpoint, string};
#[cfg(unix)]
use crate::classifier::shlex;
use crate::json::{self, Json};
#[cfg(unix)]
use crate::pystr;

/// The child-only environment variable that carries a Responses endpoint's key to Codex.
pub const KEY_VARIABLE: &str = "GOBBY_CODEX_ENDPOINT_API_KEY";
#[cfg(unix)]
const EXEC_TIMEOUT: Duration = Duration::from_secs(120);
#[cfg(unix)]
const EXEC_GRACE: Duration = Duration::from_secs(2);
/// How long a killed child may take to be reaped.
#[cfg(unix)]
const KILL_GRACE: Duration = Duration::from_secs(2);
#[cfg(unix)]
const ONE_SHOT_DIRECTIVE: &str = "Non-interactive one-shot request: answer directly from the \
     information in this prompt. Do not use tools, run commands, read or write files, or \
     explore the workspace; any tool request will be denied. Do not narrate plans or actions. \
     Reply with only the requested output.";

/// The endpoint's key, which a reference that did not resolve is not.
pub fn api_key(endpoint: &ProbeEndpoint) -> Result<&str, String> {
    endpoint
        .api_key
        .as_deref()
        .filter(|key| !key.is_empty() && !key.starts_with("$secret:"))
        .ok_or_else(|| {
            "Generation endpoint API key is unavailable; configure its referenced secret".to_owned()
        })
}

/// The Responses endpoint's `-c` overrides (Python `codex_endpoint_config_overrides`). They
/// name the key's variable and never hold the key.
pub fn config_overrides(endpoint: &ProbeEndpoint) -> Vec<String> {
    let quoted = |text: &str| json::dumps(&string(text));
    let provider = provider_id(&endpoint.name);
    let setting = |name: &str, value: String| format!("model_providers.{provider}.{name}={value}");
    vec![
        format!("model_provider={}", quoted(&provider)),
        format!("model={}", quoted(&endpoint.model)),
        setting("name", quoted(&display_name(&endpoint.name))),
        setting("base_url", quoted(&endpoint.api_base)),
        setting("env_key", quoted(KEY_VARIABLE)),
        setting("wire_api", quoted("responses")),
        format!(
            "shell_environment_policy.exclude={}",
            json::dumps(&Json::Array(vec![string(KEY_VARIABLE)]))
        ),
        "features.shell_snapshot=false".to_owned(),
    ]
}

pub(super) fn provider_id(endpoint_name: &str) -> String {
    format!("gobby_endpoint_{endpoint_name}")
}

/// `str.title` of the name's words. Endpoint names are ASCII.
fn display_name(endpoint_name: &str) -> String {
    if endpoint_name == "openrouter" {
        return "OpenRouter".to_owned();
    }
    let mut after_letter = false;
    endpoint_name
        .replace(['-', '_'], " ")
        .chars()
        .map(|character| {
            let titled = if after_letter {
                character.to_ascii_lowercase()
            } else {
                character.to_ascii_uppercase()
            };
            after_letter = character.is_ascii_alphabetic();
            titled
        })
        .collect()
}

/// The Codex programs of one Responses endpoint.
#[cfg(unix)]
pub(super) struct Codex<'a> {
    host: &'a Host,
    endpoint: &'a ProbeEndpoint,
    key: &'a str,
    cleanup: Cleanup,
}

#[cfg(unix)]
impl<'a> Codex<'a> {
    pub(super) fn new(
        host: &'a Host,
        endpoint: &'a ProbeEndpoint,
        cleanup: Cleanup,
    ) -> Result<Self, Failure> {
        Ok(Self {
            host,
            endpoint,
            key: api_key(endpoint)?,
            cleanup,
        })
    }

    /// Where dropped Codex processes leave their endings for `probe()` to await.
    pub(super) fn cleanup(&self) -> &Cleanup {
        &self.cleanup
    }

    pub(super) fn endpoint(&self) -> &ProbeEndpoint {
        self.endpoint
    }

    pub(super) fn key(&self) -> &str {
        self.key
    }

    pub(super) fn model(&self) -> &str {
        &self.endpoint.model
    }

    /// The `-c` overrides, which name the key's variable and never hold the key.
    pub(super) fn config_overrides(&self) -> Vec<String> {
        config_overrides(self.endpoint)
    }

    /// The executable that Python's `shutil.which("codex")` finds on the host's `PATH`.
    pub(super) fn program(&self) -> Option<PathBuf> {
        let (_, path) = self
            .host
            .env
            .iter()
            .rev()
            .find(|(name, _)| name == "PATH")?;
        if path.is_empty() {
            return None;
        }
        std::env::split_paths(path)
            .map(|directory| directory.join("codex"))
            .find(|candidate| {
                candidate.metadata().is_ok_and(|metadata| {
                    metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
                })
            })
            .and_then(|found| std::path::absolute(found).ok())
    }

    /// The whole environment of a child: the host's, the key and `extra`, without the
    /// daemon's own agent token. Codex hooks would register nested sessions, so they are off.
    pub(super) fn environment(
        &self,
        extra: Option<(&str, PathBuf)>,
    ) -> BTreeMap<OsString, OsString> {
        let mut environment: BTreeMap<OsString, OsString> = self.host.env.iter().cloned().collect();
        environment.extend(extra.map(|(name, value)| (name.into(), value.into())));
        environment.insert(KEY_VARIABLE.into(), self.key.into());
        environment.remove(&OsString::from("GOBBY_AGENT_API_TOKEN"));
        environment.insert("GOBBY_HOOKS_DISABLED".into(), "1".into());
        environment
    }

    /// The endpoint's own `CODEX_HOME`, created with its parents.
    pub(super) async fn codex_home(&self) -> Result<PathBuf, Failure> {
        let home = self
            .host
            .home
            .join("codex-endpoints")
            .join(&self.endpoint.name);
        tokio::fs::create_dir_all(&home).await.map_err(io_text)?;
        Ok(home)
    }

    pub(super) async fn probe_text(&self) -> Result<(), Failure> {
        if self.generate(TEXT_PROMPT).await?.contains(TEXT_TOKEN) {
            return Ok(());
        }
        Err("Responses text probe returned an unexpected response".to_owned())
    }

    pub(super) async fn probe_json(&self) -> Result<(), Failure> {
        let reply = self
            .generate(r#"Reply with JSON object {"ok": true} and nothing else."#)
            .await?;
        match json::parse(reply.as_bytes()) {
            Ok(Json::Object(_)) => Ok(()),
            Ok(_) => Err("Responses JSON probe returned a non-object".to_owned()),
            Err(_) => Err("Responses JSON probe returned non-JSON".to_owned()),
        }
    }

    fn exec_arguments(&self, last_message: &Path) -> Vec<String> {
        let mut arguments = vec!["--ask-for-approval".to_owned(), "never".to_owned()];
        let (model, overrides): (Vec<_>, Vec<_>) = self
            .config_overrides()
            .into_iter()
            .partition(|setting| setting.starts_with("model="));
        for setting in overrides.into_iter().chain(model) {
            arguments.extend(["-c".to_owned(), setting]);
        }
        // Without the user's configuration, no MCP server or hook starts.
        arguments.extend(
            [
                "exec",
                "--ephemeral",
                "--ignore-user-config",
                "--skip-git-repo-check",
                "--ignore-rules",
                "--sandbox",
                "read-only",
                "--output-last-message",
            ]
            .map(str::to_owned),
        );
        arguments.extend([last_message.to_string_lossy().into_owned(), "-".to_owned()]);
        arguments
    }

    /// Runs `codex exec` in a new empty directory and returns its last message.
    async fn generate(&self, prompt: &str) -> Result<String, Failure> {
        let program = self.program().ok_or("Codex CLI not found in PATH")?;
        let directory = tempfile::Builder::new()
            .prefix("gobby-textgen-")
            .tempdir()
            .map_err(io_text)?;
        let last_message = directory.path().join("last-message.txt");
        let arguments = self.exec_arguments(&last_message);

        // Files and not pipes: the output is read when Codex exits, although a process
        // that it left behind may still hold them open.
        let mut stdin = tempfile::tempfile().map_err(io_text)?;
        write!(stdin, "{ONE_SHOT_DIRECTIVE}\n\n{prompt}").map_err(io_text)?;
        stdin.rewind().map_err(io_text)?;
        let stdout = tempfile::tempfile().map_err(io_text)?;
        let stderr = tempfile::tempfile().map_err(io_text)?;
        let child = Command::new(&program)
            .args(&arguments)
            .env_clear()
            .envs(self.environment(None))
            .current_dir(directory.path())
            .stdin(stdin)
            .stdout(stdout.try_clone().map_err(io_text)?)
            .stderr(stderr.try_clone().map_err(io_text)?)
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .map_err(io_text)?;
        let mut child = OwnedChild::group(child, self.cleanup.clone());
        let Ok(status) = tokio::time::timeout(EXEC_TIMEOUT, child.wait()).await else {
            child.stop().await;
            let command = std::iter::once(program.to_string_lossy().into_owned()).chain(arguments);
            return Err(format!(
                "Codex CLI timed out after {}s: {}",
                EXEC_TIMEOUT.as_secs(),
                shlex::join(command)
            ));
        };
        let status = status.map_err(io_text)?;
        if !status.success() {
            let mut message = output(stderr)?;
            if message.is_empty() {
                message = output(stdout)?;
            }
            return Err(format!(
                "Codex CLI failed with exit code {}: {message}",
                exit_code(status)
            ));
        }
        let reply = tokio::fs::read_to_string(&last_message)
            .await
            .map_err(io_text)?;
        Ok(pystr::strip(&reply).to_owned())
    }
}

#[cfg(unix)]
pub(super) fn io_text(error: std::io::Error) -> Failure {
    error.to_string()
}

#[cfg(unix)]
fn output(mut file: File) -> Result<String, Failure> {
    let mut bytes = Vec::new();
    file.rewind().map_err(io_text)?;
    file.read_to_end(&mut bytes).map_err(io_text)?;
    Ok(pystr::strip(&String::from_utf8_lossy(&bytes)).to_owned())
}

/// Python's return code, which is the negative number of a signal that ended the child.
#[cfg(unix)]
fn exit_code(status: ExitStatus) -> i32 {
    status
        .code()
        .unwrap_or_else(|| -status.signal().unwrap_or_default())
}

/// A child that does not outlive its probe. Dropping it, as the chain's deadline does, ends
/// it on a task of its own.
#[cfg(unix)]
pub(super) struct OwnedChild {
    child: Option<Child>,
    group: bool,
    grace: Duration,
    cleanup: Cleanup,
}

#[cfg(unix)]
impl OwnedChild {
    /// The leader of a process group, all of which is ended.
    fn group(child: Child, cleanup: Cleanup) -> Self {
        Self {
            child: Some(child),
            group: true,
            grace: EXEC_GRACE,
            cleanup,
        }
    }

    /// A child that gets `grace` to exit after `SIGTERM`.
    pub(super) fn single(child: Child, grace: Duration, cleanup: Cleanup) -> Self {
        Self {
            child: Some(child),
            group: false,
            grace,
            cleanup,
        }
    }

    /// Moves the child to a new owner.
    pub(super) fn hand_over(&mut self) -> Self {
        Self {
            child: self.child.take(),
            group: self.group,
            grace: self.grace,
            cleanup: self.cleanup.clone(),
        }
    }

    pub(super) fn cleanup(&self) -> &Cleanup {
        &self.cleanup
    }

    pub(super) async fn wait(&mut self) -> std::io::Result<ExitStatus> {
        match &mut self.child {
            Some(child) => child.wait().await,
            None => Err(std::io::Error::other("the child was stopped")),
        }
    }

    pub(super) fn has_exited(&mut self) -> bool {
        self.child
            .as_mut()
            .is_none_or(|child| !matches!(child.try_wait(), Ok(None)))
    }

    /// Ends the child and waits for that. A deadline that drops this wait leaves the ending
    /// registered, so probe() still waits for it.
    pub(super) async fn stop(&mut self) {
        let (ended, ending) = oneshot::channel();
        if self.end(Some(ended)) {
            // The sender only drops unsent with the runtime, which then kills the child.
            let _ = ending.await;
        }
    }

    /// Starts ending the child on a task that probe() awaits when its deadline drops the
    /// chain, and says whether it started. `ended` hears when the child has ended.
    fn end(&mut self, ended: Option<oneshot::Sender<()>>) -> bool {
        let Some(child) = self.child.take() else {
            return false;
        };
        if child.id().is_none() {
            return false;
        }
        // Without a runtime, dropping the child kills it.
        let Ok(runtime) = Handle::try_current() else {
            return false;
        };
        let (group, grace) = (self.group, self.grace);
        self.cleanup.register(runtime.spawn(async move {
            end(child, group, grace).await;
            if let Some(ended) = ended {
                let _ = ended.send(());
            }
        }));
        true
    }
}

#[cfg(unix)]
impl Drop for OwnedChild {
    fn drop(&mut self) {
        self.end(None);
    }
}

#[cfg(unix)]
async fn end(mut child: Child, group: bool, grace: Duration) {
    signal(&child, group, Signal::SIGTERM);
    if tokio::time::timeout(grace, child.wait()).await.is_ok() {
        return;
    }
    signal(&child, group, Signal::SIGKILL);
    if tokio::time::timeout(KILL_GRACE, child.wait())
        .await
        .is_err()
    {
        tracing::warn!(target: "gobby.runtime", "a killed Codex process did not exit");
    }
}

/// Signals a child that was not reaped yet, so its pid still names it.
#[cfg(unix)]
fn signal(child: &Child, group: bool, signal: Signal) {
    let Some(pid) = child.id().and_then(|pid| i32::try_from(pid).ok()) else {
        return;
    };
    let pid = Pid::from_raw(pid);
    let sent = if group {
        killpg(pid, signal)
    } else {
        kill(pid, signal)
    };
    if let Err(error) = sent {
        tracing::debug!(target: "gobby.runtime", "signal a Codex process: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::display_name;

    #[test]
    fn display_names_match_python_title() {
        for (name, title) in [
            ("openrouter", "OpenRouter"),
            ("my-fast_endpoint", "My Fast Endpoint"),
            ("k3-2nd", "K3 2Nd"),
            ("a1b", "A1B"),
        ] {
            assert_eq!(display_name(name), title);
        }
    }
}
