//! What the Claude chat host needs from the daemon: the inputs of its process, the queue of
//! waiting context, the transcript path and the model's window.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use gobby_ai::AiState;
use gobby_ai::llm::endpoint_prepare;
use gobby_chat::hosts::claude::ports::{
    ClaudePort, ClaudeProcess, Paged, PreparedEndpoint, PreparedModel, StagedContext,
};
use gobby_chat::hosts::launch::{LaunchHistory, ProviderLaunch, SandboxPolicy};
use gobby_chat::ws_turn::TurnIdentity;
#[cfg(unix)]
use gobby_core::acp::SandboxRequest;
use gobby_core::acp::{ChildEnvironment, SupervisorCommand};
use gobby_core::child::WATCHDOG_ARG;
use gobby_core::config::context_delivery::page_room;
use gobby_core::postgres_pool::{FenceCapture, Pool, Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::{SessionVariableError, mutate_in};
use gobby_ingress::adapters::context_delivery::ADDITIONAL_CONTEXT_LIMIT;
use gobby_ingress::adapters::degradation::{
    CARRIED_CONTEXT_VARIABLE, ContextEffect, ContextPiece, carried_context, page_context,
};
use gobby_sessions::detail::marked_override;
use gobby_sessions::hook_rows::{HookMutationScope, HookRows};
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::owner::ContextOverridesRead;
use gobby_sessions::transcript_processing::ModelWindows;
use gobby_sessions::variables::stored_or_default;
use serde_json::{Value, json};
use uuid::Uuid;

use super::context_route::{self, ChatOwner};
use crate::ai_transport::configured_model_cli_base;
use crate::chat_launch::load_launch_history;
use crate::nodes::agents::executable::find_on_path;
use crate::nodes::agents::provider_env::allowed_ambient;
#[cfg(unix)]
use crate::nodes::agents::sandbox::chat::{ChatSandbox, checked_policy};

pub const NO_CLI: &str = "The Claude CLI was not found";
pub const NO_GMCP: &str = "The managed gmcp helper was not found";
pub const NO_FOLDER: &str = "The chat's working directory is not an existing absolute folder";
/// Given to the CLI as the key of an endpoint without one, so that it does not use the user's
/// own sign-in there. It is no secret.
pub const NO_ENDPOINT_KEY: &str = "gobby-endpoint-without-key";
pub const SANDBOX: &str = "Claude chat sandbox policy is unavailable";
pub const NO_LEASE: &str = "The daemon does not hold its write lease";
pub const QUEUE_UNREADABLE: &str = "The chat's waiting context could not be read";
pub const QUEUE_CHANGED: &str = "The chat's waiting context changed meanwhile";
pub const QUEUE_NOT_STORED: &str = "The chat's waiting context could not be stored";
pub const TRANSCRIPT_REFUSED: &str = "The transcript path was refused";
pub const NOT_PAGED: &str = "The chat's context could not be split into pages";

const PROMPT: &str = "You are Gobby, a helpful AI coding assistant.";
/// The label of every context part. Python names some of them.
const PART: &str = "response.context";
pub struct ClaudeChatPort {
    pub pool: Arc<Pool>,
    pub status: StatusSink,
    pub machine_id: Uuid,
    /// The daemon's own Gobby home. It holds the managed gmcp helper.
    pub gobby_home: PathBuf,
    #[cfg(unix)]
    pub sandbox: Arc<ChatSandbox>,
    /// The daemon's environment. Only listed names reach the CLI.
    pub ambient: BTreeMap<String, String>,
    pub windows: Arc<dyn ModelWindows>,
    pub overrides: Arc<dyn ContextOverridesRead>,
    /// Prepares the model of a generation endpoint and observes its context limit.
    pub ai: Arc<AiState>,
}

struct EndpointLaunch {
    endpoint: endpoint_prepare::PreparedEndpoint,
    child_base: String,
}

/// Every refusal is a fixed text, so neither a log nor the caller gets a path or an entry.
fn refused(text: &'static str) -> String {
    tracing::warn!("{text}");
    text.into()
}

fn child(env: BTreeMap<String, String>) -> ChildEnvironment {
    env.into_iter()
        .map(|(name, value)| (name.into(), value.into()))
        .collect()
}

fn pieces(queue: &[Value]) -> Vec<ContextPiece> {
    let read = |()| Ok::<_, ()>(Value::Array(queue.to_vec()));
    carried_context(Some(()), read, |()| {}).unwrap_or_default()
}

/// How many of the last `left` entries each part left waiting. Only the first entry of a queue
/// is ever split, so every other part waits whole or not at all.
fn waiting_entries(mut waiting: Vec<usize>, pending_is_empty: bool, mut left: usize) -> Vec<usize> {
    let first = if pending_is_empty {
        waiting.iter().position(|entries| *entries > 0)
    } else {
        None
    };
    for (index, entries) in waiting.iter_mut().enumerate().rev() {
        *entries = if Some(index) == first {
            left
        } else {
            left.min(*entries)
        };
        left -= *entries;
    }
    waiting
}

/// Whether an entry can still be delivered when it reaches the front of the queue, whatever
/// waits behind it.
fn deliverable(body: &str) -> bool {
    let limit = ADDITIONAL_CONTEXT_LIMIT;
    if body.chars().count() <= page_room(limit) {
        return true;
    }
    // The blanks fill one answer, so the paging code has to split the body.
    let filled = format!("{}\n\n{body}", " ".repeat(limit));
    page_context(
        &[(PART.to_owned(), filled)],
        Some(Vec::new()),
        limit,
        |_| Ok(()),
    )
    .is_ok()
}

/// The queue after a commit, or `None` when nothing is to be written: the commit was applied
/// before, or another delivery took the entries.
fn committed(queue: &[Value], staged: &StagedContext) -> Result<Option<Vec<Value>>, &'static str> {
    let StagedContext { stored, rest } = staged;
    let added = if !stored.is_empty() && queue.starts_with(stored) {
        &queue[stored.len()..]
    } else if queue.starts_with(rest) {
        return Ok(None);
    } else if stored.is_empty() {
        queue
    } else {
        return Err(QUEUE_CHANGED);
    };
    Ok(Some([rest.as_slice(), added].concat()))
}

/// Whether the session is this machine's and in this project.
async fn owns(
    tx: &Transaction<'_>,
    session: Uuid,
    scope: HookMutationScope,
) -> Result<bool, TransactionError> {
    let row = tx
        .query_opt(
            "SELECT 1 FROM sessions WHERE id = $1 AND project_id = $2 AND machine_id = $3",
            &[&session, &scope.project_id, &scope.machine_id],
        )
        .await?;
    Ok(row.is_some())
}

/// Whether `path`, or the nearest part of it that exists, resolves to a place in `folder`.
fn inside(path: &Path, folder: &Path) -> bool {
    let mut existing = path;
    loop {
        match existing.symlink_metadata() {
            Ok(_) => break,
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(_) => return false,
        }
        let Some(parent) = existing.parent() else {
            return false;
        };
        existing = parent;
    }
    existing
        .canonicalize()
        .is_ok_and(|resolved| resolved.starts_with(folder))
}

impl ClaudeChatPort {
    fn session(&self, target: &TurnIdentity) -> Option<(Uuid, HookMutationScope)> {
        let scope = HookMutationScope {
            machine_id: self.machine_id,
            project_id: target.project_id.parse().ok()?,
        };
        Some((target.session_id.parse().ok()?, scope))
    }

    /// The CLI's variables from the daemon. On an endpoint it gets that endpoint's address and
    /// key, and nothing of the daemon's own provider settings or sign-in.
    fn environment(&self, endpoint: Option<&EndpointLaunch>) -> BTreeMap<String, String> {
        let provider = if endpoint.is_some() { "" } else { "claude" };
        let mut env = allowed_ambient(provider, &self.ambient);
        for name in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "NO_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
            "no_proxy",
            "NODE_EXTRA_CA_CERTS",
            "SSL_CERT_FILE",
            "SSL_CERT_DIR",
            "CLAUDE_CODE_CLIENT_CERT",
            "CLAUDE_CODE_CLIENT_KEY",
            "CLAUDE_CODE_CLIENT_KEY_PASSPHRASE",
        ] {
            if let Some(value) = self.ambient.get(name).filter(|value| !value.is_empty()) {
                env.insert(name.into(), value.clone());
            }
        }
        // A relative entry would be looked up in the chat's folder.
        let path = env.remove("PATH").unwrap_or_default();
        let path: Vec<&str> = path
            .split(':')
            .filter(|entry| Path::new(entry).is_absolute())
            .collect();
        env.insert("PATH".into(), path.join(":"));
        let own = match endpoint {
            Some(_) => "DISABLE_AUTOUPDATER",
            None => "CLAUDE_CODE_OAUTH_TOKEN",
        };
        if let Some(value) = self.ambient.get(own).filter(|value| !value.is_empty()) {
            env.insert(own.into(), value.clone());
        }
        if let Some(launch) = endpoint {
            let key = launch.endpoint.key.as_deref().unwrap_or(NO_ENDPOINT_KEY);
            env.insert("ANTHROPIC_BASE_URL".into(), launch.child_base.clone());
            env.insert("ANTHROPIC_AUTH_TOKEN".into(), key.into());
            // The prepared HTTP endpoint is a checked numeric address. Keep it direct
            // even when the daemon's bypass list only names the original hostname.
            if let Ok(base) = launch.child_base.parse::<http::Uri>()
                && base.scheme_str() == Some("http")
                && let Some(host) = base.host()
            {
                let host = host.trim_matches(['[', ']']);
                let upper = env.get("NO_PROXY").or_else(|| env.get("no_proxy"));
                let lower = env.get("no_proxy").or(upper);
                let bypass = |list: Option<&String>| match list.map(String::as_str) {
                    Some("*") => "*".into(),
                    Some(list) => format!("{list},{host}"),
                    None => host.into(),
                };
                let upper = bypass(upper);
                let lower = bypass(lower);
                env.insert("NO_PROXY".into(), upper);
                env.insert("no_proxy".into(), lower);
            }
        }
        env
    }

    /// Everything but the model. It refuses what it can before a model server is asked.
    fn inputs(
        &self,
        target: &TurnIdentity,
        launch: &ProviderLaunch,
    ) -> Result<ClaudeProcess, &'static str> {
        if !launch.cwd.is_absolute() || !launch.cwd.is_dir() {
            return Err(NO_FOLDER);
        }
        let env = self.environment(None);
        let cli_path = find_on_path(&env["PATH"], "claude").ok_or(NO_CLI)?;
        let home = self.gobby_home.display().to_string();
        let gmcp = find_on_path(&format!("{home}/bin"), "gmcp").ok_or(NO_GMCP)?;
        let own = [
            ("GOBBY_HOME", home.as_str()),
            ("GOBBY_PROJECT_ID", target.project_id.as_str()),
            ("GOBBY_SESSION_ID", target.session_id.as_str()),
            ("GOBBY_SOURCE", "claude"),
            ("MCP_TIMEOUT", "120000"),
        ];
        Ok(ClaudeProcess {
            cli_path,
            supervisor: SupervisorCommand {
                executable: std::env::current_exe().map_err(|_| NO_CLI)?,
                dispatch_arg: WATCHDOG_ARG.into(),
            },
            model: None,
            sandbox_prepare: None,
            parent_env: child(env),
            env_overrides: Default::default(),
            required_env: own.map(|(name, value)| (name.into(), value.into())).into(),
            settings: None,
            sandbox_lists: None,
            mcp_servers: json!({"gobby": {"command": gmcp, "args": []}}),
            system_prompt: system_prompt(target, launch),
            current_branch: None,
            worktree_path: None,
        })
    }

    async fn start(
        &self,
        target: &TurnIdentity,
        launch: &ProviderLaunch,
    ) -> Result<ClaudeProcess, &'static str> {
        let mut inputs = self.inputs(target, launch)?;
        if let SandboxPolicy::Enabled(policy) = &launch.sandbox.policy {
            #[cfg(unix)]
            {
                checked_policy(policy).map_err(|_| SANDBOX)?;
                inputs.sandbox_prepare = Some(self.sandbox.prepare());
            }
            #[cfg(not(unix))]
            {
                let _ = policy;
                return Err(SANDBOX);
            }
        }
        if let Some(model) = launch.model.as_deref() {
            let (model, endpoint) = self.prepared(target, model).await?;
            inputs.model = Some(model);
            if let Some(endpoint) = endpoint {
                inputs.parent_env = child(self.environment(Some(&endpoint)));
                #[cfg(unix)]
                if let Some(prepare) = inputs.sandbox_prepare.take() {
                    if endpoint.endpoint.key.is_some() && endpoint.child_base.starts_with("http://")
                    {
                        tracing::warn!(target: "gobby.chat", "The chat sandbox keeps the configured HTTP endpoint key masked");
                    }
                    let base = endpoint.child_base;
                    inputs.sandbox_prepare = Some(Arc::new(move |mut request: SandboxRequest| {
                        request.api_base = Some(base.clone());
                        prepare(request)
                    }));
                }
            }
        } else {
            self.store_route(target, None).await;
        }
        Ok(inputs)
    }

    /// Makes a model available and stores where it runs. A failure leaves the stored route
    /// alone, because the old model goes on running.
    async fn prepared(
        &self,
        target: &TurnIdentity,
        model: &str,
    ) -> Result<(PreparedModel, Option<EndpointLaunch>), &'static str> {
        let Some(endpoint) = endpoint_prepare::prepare(&self.ai, model).await? else {
            self.store_route(target, None).await;
            let plain = PreparedModel {
                name: model.into(),
                endpoint: None,
            };
            return Ok((plain, None));
        };
        let child_base = configured_model_cli_base(&endpoint.api_base)
            .await
            .map_err(|_| endpoint_prepare::ADDRESS)?;
        let mut observed = None;
        if let (Some(route), Some(service)) = (&endpoint.route, self.ai.local_context()) {
            service.refresh(route.clone()).await;
            observed = service.get_observation(route).await;
        }
        let stored = endpoint.stored_route();
        self.store_route(target, stored.map(|route| (route, json!(observed))))
            .await;
        let limit = observed.and_then(|observed| observed.effective_limit);
        let prepared = PreparedModel {
            name: endpoint.model.clone(),
            endpoint: Some(PreparedEndpoint {
                identity: endpoint.identity.value(),
                is_local: endpoint.route.is_some(),
                limit: limit.and_then(|limit| u64::try_from(limit).ok()),
            }),
        };
        Ok((
            prepared,
            Some(EndpointLaunch {
                endpoint,
                child_base,
            }),
        ))
    }

    /// Stores the local route and its observation, or removes both. The chat runs without them,
    /// so a failure is only logged.
    async fn store_route(&self, target: &TurnIdentity, context: Option<(Value, Value)>) {
        let Some(owner) = ChatOwner::from_turn(target, self.machine_id) else {
            return;
        };
        if context_route::settle(&self.pool, owner, "claude", context)
            .await
            .is_err()
        {
            tracing::warn!("The chat's local model route could not be stored");
        }
    }

    /// The stored queue. Nothing if it cannot be read or belongs to another chat.
    async fn queue(&self, target: &TurnIdentity) -> Option<Vec<Value>> {
        let (session, scope) = self.session(target)?;
        let stored = self
            .pool
            .read_snapshot(async |tx| {
                if !owns(tx, session, scope).await? {
                    return Ok::<_, SessionVariableError>(None);
                }
                let stored = stored_or_default(tx, session, CARRIED_CONTEXT_VARIABLE).await?;
                Ok(Some(stored.unwrap_or_default()))
            })
            .await;
        let stored = stored.ok()??;
        Some(match stored {
            Value::Array(entries) => entries,
            _ => Vec::new(),
        })
    }

    async fn paged(
        &self,
        target: &TurnIdentity,
        staged: Option<&StagedContext>,
        owed: &[Value],
        parts: Vec<String>,
    ) -> Result<Paged, &'static str> {
        let (stored, mut pending) = match staged {
            Some(staged) => {
                let pending = pieces(&staged.rest);
                if pending.len() != staged.rest.len() {
                    return Err(QUEUE_UNREADABLE);
                }
                (staged.stored.clone(), pending)
            }
            None => {
                let stored = self.queue(target).await.ok_or(QUEUE_UNREADABLE)?;
                let mut pending = pieces(&stored);
                pending.retain(|piece| {
                    if piece.can_page(ADDITIONAL_CONTEXT_LIMIT) {
                        return true;
                    }
                    tracing::warn!(session_id = %target.session_id, "Skipped an unsplittable stored chat context entry");
                    false
                });
                // Keep the original rows for the compare at delivery acknowledgement.
                (stored, pending)
            }
        };
        let owed_pieces = pieces(owed);
        if owed_pieces.len() != owed.len() {
            return Err(QUEUE_UNREADABLE);
        }
        pending.extend(owed_pieces);
        let pending_is_empty = pending.is_empty();
        let is_queued = |body: &str| {
            pending
                .iter()
                .any(|piece| piece.number == 0 && piece.part == PART && piece.body == body)
        };
        let waiting = parts
            .iter()
            .map(|body| usize::from(!body.is_empty() && !is_queued(body)))
            .collect();
        let fresh: Vec<_> = parts
            .iter()
            .map(|body| (PART.to_owned(), body.clone()))
            .collect();
        let mut rest = Vec::new();
        let text = page_context(&fresh, Some(pending), ADDITIONAL_CONTEXT_LIMIT, |effect| {
            if let ContextEffect::Stage(waiting) = effect {
                rest = waiting.iter().map(|piece| json!(piece)).collect();
            }
            Ok(())
        })
        .map_err(|_| NOT_PAGED)?;
        let waiting = waiting_entries(waiting, pending_is_empty, rest.len());
        // Once queued, a part that cannot be split would end every later turn.
        let mut queued = parts.iter().zip(&waiting).filter(|(_, left)| **left > 0);
        if !queued.all(|(body, _)| deliverable(body)) {
            return Err(NOT_PAGED);
        }
        Ok(Paged {
            text: (!text.is_empty()).then_some(text),
            waiting,
            context: StagedContext { stored, rest },
        })
    }

    async fn store(
        &self,
        target: &TurnIdentity,
        lease: &FenceCapture,
        staged: &StagedContext,
    ) -> Result<(), &'static str> {
        // The pool would run an unarmed transaction without its fence.
        if !lease.is_armed_for(&self.pool) {
            return Err(NO_LEASE);
        }
        if staged.stored == staged.rest {
            return Ok(());
        }
        let (session, scope) = self.session(target).ok_or(QUEUE_NOT_STORED)?;
        let change = self.pool.fenced_transaction(None, async |tx| {
            if !owns(tx, session, scope).await? {
                return Ok::<_, SessionVariableError>(Err(QUEUE_NOT_STORED));
            }
            mutate_in(
                tx,
                session,
                &[CARRIED_CONTEXT_VARIABLE],
                false,
                |variables| {
                    let queue = variables
                        .get(CARRIED_CONTEXT_VARIABLE)
                        .and_then(Value::as_array)
                        .map_or(&[][..], Vec::as_slice);
                    match committed(queue, staged) {
                        Ok(Some(queue)) => {
                            variables.insert(CARRIED_CONTEXT_VARIABLE.into(), Value::Array(queue));
                            (Ok(()), true)
                        }
                        Ok(None) => (Ok(()), false),
                        Err(error) => (Err(error), false),
                    }
                },
            )
            .await
        });
        let stored = lease.clone().scope(change).await;
        stored.unwrap_or(Err(QUEUE_NOT_STORED))
    }

    /// Where the CLI keeps its transcripts, with links resolved.
    fn projects(&self) -> Option<PathBuf> {
        let env = allowed_ambient("claude", &self.ambient);
        let config = match env.get("CLAUDE_CONFIG_DIR") {
            Some(folder) => PathBuf::from(folder),
            None => Path::new(env.get("HOME")?).join(".claude"),
        };
        config.join("projects").canonicalize().ok()
    }

    async fn store_transcript(
        &self,
        target: &TurnIdentity,
        provider_session_id: &str,
        path: &Path,
    ) -> Option<()> {
        // Before the checks, so that a lease lost since then stores nothing.
        let lease = self.pool.capture_fence();
        if !lease.is_armed_for(&self.pool) {
            return None;
        }
        // Only an id may become part of a file name.
        Uuid::parse_str(provider_session_id).ok()?;
        let named = path.file_name()? == format!("{provider_session_id}.jsonl").as_str();
        let plain =
            path.is_absolute() && !path.components().any(|part| part == Component::ParentDir);
        if !named || !plain || !inside(path, &self.projects()?) {
            return None;
        }
        let path = path.to_str()?;
        let (session, scope) = self.session(target)?;
        let rows = HookRows::new(&self.pool, &self.status, None, self.machine_id);
        let store = async {
            let row = rows.get(session).await.ok()??;
            rows.update_transcript_path_in_scope(scope, &row, path)
                .await
                .ok()?
        };
        let row = lease.scope(store).await?;
        // Another writer may have been faster.
        (row.transcript_path.as_deref() == Some(path)).then_some(())
    }
}

/// Python's prompt of a web chat. A resumed session already has it.
fn system_prompt(target: &TurnIdentity, launch: &ProviderLaunch) -> String {
    if launch.provider_resume_id.is_some() {
        return String::new();
    }
    let given = |text: &Option<String>, fallback: &str| match text.as_deref() {
        None | Some("") => fallback.to_owned(),
        Some(text) => text.to_owned(),
    };
    let base = given(&launch.system_prompt_override, PROMPT);
    let session = given(&launch.session_ref, &target.session_id);
    let folder = launch.cwd.display();
    let project = &target.project_id;
    format!(
        "{base}\n\n## Environment\n- Working directory: {folder}\n\
         - Session ID: {session} (use for session_id params in MCP tools)\n\
         - Project ID: {project}\n"
    )
}

impl ClaudePort for ClaudeChatPort {
    fn process<'a>(
        &'a self,
        target: &'a TurnIdentity,
        launch: &'a ProviderLaunch,
    ) -> BoxFut<'a, Result<ClaudeProcess, String>> {
        Box::pin(async move { self.start(target, launch).await.map_err(refused) })
    }

    fn history<'a>(
        &'a self,
        target: &'a TurnIdentity,
        source_session_id: Option<&'a str>,
    ) -> BoxFut<'a, LaunchHistory> {
        Box::pin(load_launch_history(
            &self.pool,
            self.machine_id,
            target,
            source_session_id,
        ))
    }

    fn deliverable(&self, text: &str) -> bool {
        deliverable(text)
    }

    fn lease(&self) -> Result<FenceCapture, String> {
        let lease = self.pool.capture_fence();
        if lease.is_armed_for(&self.pool) {
            Ok(lease)
        } else {
            Err(refused(NO_LEASE))
        }
    }

    fn page<'a>(
        &'a self,
        target: &'a TurnIdentity,
        staged: Option<&'a StagedContext>,
        owed: &'a [Value],
        parts: Vec<String>,
    ) -> BoxFut<'a, Result<Paged, String>> {
        Box::pin(async move {
            let paged = self.paged(target, staged, owed, parts).await;
            paged.map_err(refused)
        })
    }

    fn commit<'a>(
        &'a self,
        target: &'a TurnIdentity,
        lease: &'a FenceCapture,
        staged: &'a StagedContext,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move { self.store(target, lease, staged).await.map_err(refused) })
    }

    fn transcript<'a>(
        &'a self,
        target: &'a TurnIdentity,
        provider_session_id: &'a str,
        path: &'a Path,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            self.store_transcript(target, provider_session_id, path)
                .await
                .ok_or_else(|| refused(TRANSCRIPT_REFUSED))
        })
    }

    fn prepare<'a>(
        &'a self,
        target: &'a TurnIdentity,
        model: &'a str,
    ) -> BoxFut<'a, Result<PreparedModel, String>> {
        Box::pin(async move {
            let (model, _) = self.prepared(target, model).await.map_err(refused)?;
            Ok(model)
        })
    }

    fn endpoint_identity(&self, model: &str) -> Option<u64> {
        Some(endpoint_prepare::current_identity(&self.ai, model)?.value())
    }

    /// An endpoint's model never gets the window of a Claude model with the same name. An
    /// override only lowers what was observed on this machine.
    fn context_window<'a>(&'a self, model: &'a PreparedModel) -> BoxFut<'a, Option<u64>> {
        Box::pin(async move {
            let overrides = self.overrides.context_window_overrides().await.ok()?;
            let chosen = marked_override(&model.name, Some(&overrides));
            let Some(endpoint) = &model.endpoint else {
                let window = match chosen {
                    Some(window) => window,
                    None => self.windows.context_window("claude", &model.name).await?,
                };
                return u64::try_from(window).ok();
            };
            let chosen = chosen.and_then(|window| u64::try_from(window).ok());
            if !endpoint.is_local {
                return chosen;
            }
            let limit = endpoint.limit?;
            Some(chosen.map_or(limit, |window| window.min(limit)))
        })
    }
}
