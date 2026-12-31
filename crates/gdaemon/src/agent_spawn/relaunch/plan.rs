//! What a parked run recorded, and whether and how it can start again today.
//!
//! Nothing here creates a successor. The only write fences a run whose definition is gone.

use std::path::Path;

use deadpool_postgres::tokio_postgres::Row;
use gobby_agents::runs::relaunch as transitions;
use gobby_agents::spawn_eligibility::MAX_AGENT_DEPTH;
use gobby_agents::spawn_write_grants::revalidate_write_grant;
use gobby_core::postgres_pool::Transaction;
use gobby_templates::{FencedReadError, read_enabled_agent_definition_fenced};
use gobby_terminals::workspace_placement::PlacementTarget;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::hub_launch::composition::LaunchIdentity;
use crate::node_commands::{
    DroidMode, PromptTransport, Sandbox, SandboxBackend, SpawnMode, SpawnMonitor, SpawnPayload,
    SpawnWorkspace,
};
use crate::nodes::agents::commands::PREPARE_TIMEOUT;

use super::super::safety::canonical_roots;
use super::super::{OWN_CREDENTIALS, SpawnError, SpawnHost, dispatch, preflight};

const PROVIDERS: [&str; 5] = ["agy", "claude", "grok", "codex", "droid"];
const CONTINUATION: &str = concat!(
    "Continue the interrupted task after the Gobby daemon stopped. Inspect the current ",
    "workspace state, preserve any existing work, and continue from where the prior run left off.",
);

/// A parked run that still owns its session.
pub(super) struct Parked {
    pub(super) run: Uuid,
    pub(super) child: Uuid,
    pub(super) metadata: Map<String, Value>,
    pub(super) provider: String,
    pub(super) model: Option<String>,
    pub(super) is_local: bool,
    pub(super) agent: Option<String>,
    continuation: Option<String>,
    sdk_session: Option<String>,
    pub(super) claimed: Option<Uuid>,
    pub(super) timeout: Option<f32>,
    external: Option<String>,
    depth: i32,
    task: Option<Uuid>,
}

/// The non-blank text stored under `key`.
pub(super) fn text<'a>(metadata: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    metadata
        .get(key)?
        .as_str()
        .filter(|text| !text.trim().is_empty())
}

impl Parked {
    fn read(row: &Row) -> anyhow::Result<Self> {
        let metadata = match row.try_get::<_, Option<Value>>(2)? {
            Some(Value::Object(metadata)) => metadata,
            // Older rows hold the object as JSON text.
            Some(Value::String(text)) => serde_json::from_str(&text)?,
            Some(Value::Null) | None => Map::new(),
            Some(_) => anyhow::bail!("resume metadata is no object"),
        };
        let provider: String = row.try_get(3)?;
        let model: Option<String> = row.try_get(4)?;
        let agent: Option<String> = row.try_get(6)?;
        let continuation: Option<String> = row.try_get(7)?;
        Ok(Self {
            run: row.try_get(0)?,
            child: row.try_get(1)?,
            provider: text(&metadata, "provider").map_or(provider, str::to_owned),
            model: text(&metadata, "model").map(str::to_owned).or(model),
            is_local: row.try_get(5)?,
            agent: text(&metadata, "agent_slug").map(str::to_owned).or(agent),
            continuation: continuation
                .filter(|prompt| !prompt.is_empty())
                .or_else(|| text(&metadata, "continuation_prompt").map(str::to_owned)),
            sdk_session: row.try_get(8)?,
            claimed: row.try_get(9)?,
            timeout: row.try_get(10)?,
            external: row.try_get(11)?,
            depth: row.try_get(12)?,
            task: row.try_get(13)?,
            metadata,
        })
    }

    /// The provider's own session to resume. A placeholder id names no provider session.
    fn thread(&self) -> Option<String> {
        text(&self.metadata, "provider_native_session_id")
            .or(self.sdk_session.as_deref().filter(|id| !id.is_empty()))
            .or_else(|| {
                self.external.as_deref().filter(|id| {
                    !id.is_empty()
                        && !id.starts_with("agent-")
                        && (self.provider == "claude" || *id != self.child.to_string())
                })
            })
            .map(str::to_owned)
    }

    /// The definition of the run while it still allows a launch in `project`, null when the run
    /// names none.
    async fn definition(
        &self,
        tx: &Transaction<'_>,
        project: Uuid,
    ) -> anyhow::Result<Option<Value>> {
        let Some(agent) = self.agent.as_deref() else {
            return Ok(Some(Value::Null));
        };
        let definition = preflight::definition(tx, agent, Some(project))
            .await
            .map_err(|_| anyhow::anyhow!("agent definition could not be read"))?;
        Ok(definition.and_then(|(enabled, body)| enabled.then_some(body)))
    }

    fn undefined(&self) -> String {
        format!(
            "resume_agent_definition_unavailable:{}",
            self.agent.as_deref().unwrap_or_default()
        )
    }

    /// The authority a successor needs, read in the transaction that writes it. No definition
    /// can change between this check and that commit.
    pub(super) async fn recheck(&self, tx: &Transaction<'_>, project: Uuid) -> Result<(), String> {
        if let Some(agent) = self.agent.as_deref() {
            // Read for its locks. `definition` answers behind them, as it did for the plan.
            match read_enabled_agent_definition_fenced(tx, agent, Some(project)).await {
                Ok(_) | Err(FencedReadError::Invalid) => {}
                Err(error) => return Err(format!("resume_preflight_failed:{error}")),
            }
        }
        match self.definition(tx, project).await {
            Ok(Some(_)) => self.check_grant().await,
            Ok(None) => Err(self.undefined()),
            Err(error) => Err(format!("resume_preflight_failed:{error}")),
        }
    }

    pub(super) async fn check_grant(&self) -> Result<(), String> {
        revalidate_write_grant(&Value::Object(self.metadata.clone()), canonical_roots)
            .await
            .map(|_| ())
            .map_err(|error| format!("resume_external_write_grant_invalid:{error}"))
    }
}

/// The launch facts of a relaunch that passed every check before its successor.
pub(super) struct Plan {
    pub(super) project: Uuid,
    project_name: String,
    pub(super) parent: Uuid,
    pub(super) cwd: String,
    root: String,
    build_root: String,
    credential_roots: Vec<String>,
    pub(super) thread: String,
    pub(super) prompt: String,
    sandbox: Sandbox,
    /// The agent definition as it is now, null without one.
    pub(super) definition: Value,
}

impl Plan {
    pub(super) fn payload(
        &self,
        parked: &Parked,
        identity: &LaunchIdentity,
        terminal: Uuid,
    ) -> SpawnPayload {
        let metadata = &parked.metadata;
        let mode = text(metadata, "execution_mode").unwrap_or("one_shot");
        SpawnPayload {
            project_name: self.project_name.clone(),
            run_id: identity.run_id.to_string(),
            session_id: identity.child_session_id.to_string(),
            parent_session_id: Some(identity.parent_session_id.to_string()),
            project_id: identity.project_id.to_string(),
            terminal_id: terminal.to_string(),
            agent_depth: u64::try_from(parked.depth).unwrap_or(0),
            max_agent_depth: MAX_AGENT_DEPTH as u64,
            workflow_name: text(metadata, "workflow").map(str::to_owned),
            provider: parked.provider.clone(),
            model: parked.model.clone(),
            prompt_transport: Some(PromptTransport::PrivateV1),
            prompt: self.prompt.clone(),
            provider_args: Vec::new(),
            reasoning_effort: text(metadata, "effective_reasoning_effort").map(str::to_owned),
            sandbox: self.sandbox.clone(),
            timeout_seconds: parked.timeout.unwrap_or_default() as u64,
            source_root: self.root.clone(),
            build_root: self.build_root.clone(),
            credential_authority_roots: self.credential_roots.clone(),
            external_write_roots: dispatch::grant_roots(metadata.get("external_write_grant")),
            workspace: SpawnWorkspace {
                mode: SpawnMode::Existing,
                path: Some(self.cwd.clone()),
                branch_name: None,
                base_branch: None,
            },
            agent_name: parked.agent.clone(),
            api_base: None,
            api_token: None,
            model_lookup: None,
            codex_oss_provider: None,
            resume_session_id: Some(self.thread.clone()),
            execution_mode: Some(mode.to_owned()),
            code_index_preflight: None,
            task_id: parked.task.map(|task| task.to_string()),
            extra_env: Default::default(),
            codex_config_overrides: Vec::new(),
            droid_mode: if mode == "interactive" {
                DroidMode::Interactive
            } else {
                DroidMode::Exec
            },
            prewarm_pre_commit_store: false,
            monitor: SpawnMonitor {
                auto_enter_agent_terminals: false,
                auto_enter_agent_interval_seconds: 1,
                auto_enter_approval_prompts: false,
                init_timeout_seconds: PREPARE_TIMEOUT.as_secs(),
            },
        }
    }
}

impl SpawnHost {
    /// `run` while it is parked, unclaimed by a successor or the reaper, and owns its session.
    pub(super) async fn parked(&self, run: Uuid) -> Result<Option<Parked>, SpawnError> {
        let row = self
            .pool
            .read_snapshot(async |tx| {
                tx.query_opt(
                    "SELECT r.id, r.child_session_id, r.resume_metadata_json, r.provider, r.model,
                            COALESCE(r.is_local, false), r.agent_name, r.continuation_prompt,
                            r.sdk_session_id, r.claimed_session_id, r.timeout_seconds,
                            s.external_id, COALESCE(s.agent_depth, 0), r.task_id
                     FROM agent_runs r JOIN sessions s ON s.id = r.child_session_id
                     WHERE r.id = $1 AND r.machine_id = $2 AND r.status = 'cancelled'
                       AND r.terminal_reason = 'daemon_stop' AND s.agent_run_id = r.id
                       AND s.status NOT IN ('expired', 'deleted')
                       AND COALESCE(r.resume_metadata_json ->> 'daemon_stop_resume_consumed_at', '') = ''
                       AND COALESCE(r.resume_metadata_json ->> 'daemon_stop_orphan_reap_started_at', '') = ''
                       AND COALESCE(r.resume_metadata_json ->> 'daemon_stop_orphan_reap_requested_at', '') = ''",
                    &[&run, &self.machine],
                )
                .await
            })
            .await
            .map_err(|_| SpawnError::Failed)?;
        row.map(|row| Parked::read(&row))
            .transpose()
            .map_err(|_| SpawnError::Failed)
    }

    /// Every check that needs no successor, in Python's order.
    pub(super) async fn plan(&self, parked: &Parked) -> Result<Result<Plan, String>, SpawnError> {
        let refuse = |error: &str| Ok(Err(error.to_owned()));
        let metadata = &parked.metadata;
        if let Err(error) = parked.check_grant().await {
            return Ok(Err(error));
        }
        if !PROVIDERS.contains(&parked.provider.as_str()) {
            return Ok(Err(format!(
                "resume_unsupported_provider:{}",
                parked.provider
            )));
        }
        let Some(thread) = parked.thread() else {
            return refuse("provider_native_session_id_missing");
        };
        let cwd = text(metadata, "cwd").or_else(|| text(metadata, "workspace_path"));
        let id = |key| text(metadata, key).and_then(|id| Uuid::parse_str(id).ok());
        let (Some(cwd), Some(project), Some(parent)) =
            (cwd, id("project_id"), id("parent_session_id"))
        else {
            return refuse("resume_metadata_incomplete");
        };
        if !Path::new(cwd).is_absolute() {
            return refuse("resume_cwd_not_absolute");
        }
        let (project_name, definition) = self
            .pool
            .read_snapshot(async |tx| {
                let name: Option<String> = tx
                    .query_opt("SELECT name FROM projects WHERE id = $1", &[&project])
                    .await?
                    .map(|row| row.try_get(0))
                    .transpose()?;
                Ok::<_, anyhow::Error>((name, parked.definition(tx, project).await?))
            })
            .await
            .map_err(|_| SpawnError::Failed)?;
        let Some(definition) = definition else {
            let error = parked.undefined();
            let fenced = transitions::refuse(&self.pool, parked.run, parked.child, &error)
                .await
                .map_err(|_| SpawnError::Failed)?;
            if fenced {
                self.deliver_failed_completion(parked.run).await;
            }
            return Ok(Err(error));
        };
        if dispatch::names_daemon_credentials(&definition) {
            return refuse(OWN_CREDENTIALS);
        }
        let Some(project_name) = project_name else {
            return refuse("resume_metadata_incomplete");
        };
        let sandbox = metadata
            .get("sandbox_config")
            .and_then(|config| serde_json::from_value::<Sandbox>(config.clone()).ok())
            .filter(|sandbox| sandbox.enabled && sandbox.backend == SandboxBackend::Srt);
        let (Some(sandbox), Some(credential_roots)) =
            (sandbox, self.io.credential_authority_roots().await)
        else {
            return refuse("sandbox_required");
        };
        let root = text(metadata, "project_path").unwrap_or(cwd).to_owned();
        let build_root = self.io.build_root(&root).await.ok_or(SpawnError::Failed)?;
        Ok(Ok(Plan {
            project,
            project_name,
            parent,
            cwd: cwd.to_owned(),
            root,
            build_root,
            credential_roots,
            thread,
            prompt: parked
                .continuation
                .clone()
                .unwrap_or_else(|| CONTINUATION.to_owned()),
            sandbox,
            definition,
        }))
    }

    /// The recorded pane position against the layout of today, or Python's refusal code. A split
    /// whose pane is gone becomes a new tab in the recorded workspace.
    pub(super) async fn resolve_placement(
        &self,
        parked: &Parked,
        project: Uuid,
    ) -> Result<Result<Option<PlacementTarget>, &'static str>, SpawnError> {
        let Some(recorded) = parked
            .metadata
            .get("placement")
            .filter(|placement| !placement.is_null())
        else {
            return Ok(Ok(None));
        };
        if self.occupancy.is_none() {
            return Ok(Err("placement_unavailable"));
        }
        // A native spawn records its request, Python the resolved position.
        let native = recorded.get("tab").or_else(|| recorded.get("split"));
        let facts = native.unwrap_or(recorded);
        let split = recorded.get("split").is_some() || recorded["kind"] == "split";
        let id = |keys: [&str; 2]| {
            keys.iter()
                .find_map(|key| facts[*key].as_str())
                .and_then(|id| Uuid::parse_str(id).ok())
        };
        let workspace = id(["workspace_id", "workspace"]);
        let pane = id(["beside_pane_id", "pane"]);
        let axis = facts["axis"]
            .as_str()
            .filter(|axis| matches!(*axis, "horizontal" | "vertical"));
        if (split && (pane.is_none() || axis.is_none())) || (!split && workspace.is_none()) {
            return Ok(Err("invalid_placement"));
        }
        self.pool
            .read_snapshot(async |tx| {
                if let (true, Some(pane), Some(axis)) = (split, pane, axis) {
                    let found: Option<Uuid> = tx
                        .query_opt(
                            "SELECT w.id FROM workspace_panes p
                             JOIN workspace_tabs t ON p.tab_id = t.id
                             JOIN workspaces w ON t.workspace_id = w.id
                             WHERE p.id = $1 AND w.machine_id = $2 AND t.project_id = $3",
                            &[&pane, &self.machine, &project],
                        )
                        .await?
                        .map(|row| row.try_get(0))
                        .transpose()?;
                    if let Some(found) = found {
                        return Ok(if workspace.is_none_or(|workspace| workspace == found) {
                            Ok(Some(PlacementTarget::Split {
                                pane,
                                axis: axis.to_owned(),
                            }))
                        } else {
                            Err("not_found")
                        });
                    }
                }
                let Some(workspace) = workspace else {
                    return Ok(Err("not_found"));
                };
                let present = tx
                    .query_opt(
                        "SELECT id FROM workspaces WHERE id = $1 AND machine_id = $2",
                        &[&workspace, &self.machine],
                    )
                    .await?
                    .is_some();
                Ok::<_, anyhow::Error>(if present {
                    Ok(Some(PlacementTarget::Tab {
                        workspace,
                        title: facts["title"].as_str().map(str::to_owned),
                    }))
                } else {
                    Err("not_found")
                })
            })
            .await
            .map_err(|_| SpawnError::Failed)
    }
}
