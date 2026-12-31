use std::collections::BTreeSet;
use std::process::{Child, Command};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use gobby_core::admission::{
    Admission, Caller, PeerClaimant, PendingSocketPeer, SocketPeerProbe, VerifiedSocketPeer,
};
use gobby_core::family::ConfigEpochPublisher;
use gobby_core::route_family::RouteFamily;
use gobby_ingress::family::{HOOKS_FAMILY, HooksFamily};
use tower_service::Service;

use super::*;
use crate::front_door::hook_execution::lanes::replay_observation::ReplayObservation;
use crate::front_door::peer_identity::{ProcessTable, SystemTable};
use crate::mcp::dispatch::{CallContext, CanonicalCall, PolicyError, PolicyOutcome};

mod matrix;

const OWNER: Uuid = Uuid::from_u128(300);
const PROJECT: Uuid = Uuid::from_u128(301);
const NODE: Uuid = Uuid::from_u128(302);
const DEPLOYMENT: &str = "synthetic-hook-corpus";
const RETIRED: [&str; 2] = ["codex-pre-model-request", "codex-post-model-request"];

struct LocalCli(Child);

impl LocalCli {
    fn start() -> Result<(Self, PendingSocketPeer)> {
        let process = Self(Command::new("sleep").arg("300").spawn()?);
        let pid = process.0.id();
        let start = SystemTable
            .start(pid)
            .context("fixture CLI process birth")?;
        let peer = VerifiedSocketPeer::new(
            pid,
            start,
            Some(PeerClaimant::Cli {
                parent_pid: pid,
                cli_pid: pid,
                start,
            }),
        );
        Ok((
            process,
            PendingSocketPeer::new(Arc::new(LocalCliPeer(peer))),
        ))
    }
}

impl Drop for LocalCli {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct LocalCliPeer(VerifiedSocketPeer);

impl SocketPeerProbe for LocalCliPeer {
    fn probe(&self) -> Option<VerifiedSocketPeer> {
        Some(self.0.clone())
    }
}

fn corpus() -> Result<Vec<Value>> {
    let mut rows = Vec::new();
    for bytes in [
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/contracts/pipeline/cases/edge.json"
        )),
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/contracts/pipeline/cases/failures.json"
        )),
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/contracts/pipeline/cases/handlers.json"
        )),
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/contracts/pipeline/cases/session_start.json"
        )),
    ] {
        let file: Value = serde_json::from_str(bytes)?;
        rows.extend(
            file["cases"]
                .as_array()
                .context("recorded cases")?
                .iter()
                .cloned(),
        );
    }
    Ok(rows)
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum CaseKind {
    Ordinary,
    Failure,
    Direct,
    Retired,
}

fn case_kind(row: &Value) -> Result<CaseKind> {
    let id = row["id"].as_str().context("recorded ID")?;
    if RETIRED.contains(&id) {
        return Ok(CaseKind::Retired);
    }
    match row["kind"].as_str() {
        Some("event") if row.get("event").is_some() => Ok(CaseKind::Direct),
        Some("event") => Ok(CaseKind::Ordinary),
        Some("collaborator_failure") => Ok(CaseKind::Failure),
        _ => anyhow::bail!("unknown corpus case kind for {id}"),
    }
}

#[test]
fn production_hook_corpus_accounts_for_every_recorded_case() -> Result<()> {
    let rows = corpus()?;
    let mut unique = BTreeSet::new();
    let mut counts = BTreeMap::new();
    let mut setups = 0;
    for row in &rows {
        let id = row["id"].as_str().context("recorded ID")?;
        ensure!(unique.insert(id), "duplicate case {id}");
        let kind = case_kind(row)?;
        *counts.entry(kind).or_insert(0) += 1;
        if kind != CaseKind::Retired {
            setups += row["setup"].as_array().context("ordered setup")?.len();
        }
    }
    assert_eq!(
        counts,
        BTreeMap::from([
            (CaseKind::Ordinary, 43),
            (CaseKind::Failure, 22),
            (CaseKind::Direct, 1),
            (CaseKind::Retired, 2),
        ])
    );
    assert_eq!(setups, 123);
    Ok(())
}

struct RouteReplay {
    served: ServedDoor,
    router: Router,
    gateway: Arc<dyn PreDispatch>,
    config_publisher: Arc<ConfigEpochPublisher>,
    inbox: PathBuf,
    hub: Uuid,
    checkout: PathBuf,
    observation: ReplayObservation,
    peer: PendingSocketPeer,
    _cli: LocalCli,
    _root: tempfile::TempDir,
}

impl RouteReplay {
    async fn new(pool: Arc<Pool>) -> Result<Self> {
        Self::for_case(pool, &Value::Null, ConfigEpoch::unpublished()).await
    }

    async fn for_case(pool: Arc<Pool>, row: &Value, epoch: ConfigEpoch) -> Result<Self> {
        Self::for_case_with_attention(pool, row, epoch, None).await
    }

    async fn for_case_with_attention(
        pool: Arc<Pool>,
        row: &Value,
        epoch: ConfigEpoch,
        attention: Option<Arc<gobby_agents::attention::AttentionStore>>,
    ) -> Result<Self> {
        let (cli, peer) = LocalCli::start()?;
        let root = tempfile::tempdir()?;
        let home = root.path().join("gobby-home");
        let checkout = root.path().join("user-home/project");
        fs::create_dir_all(checkout.join(".gobby"))?;
        fs::create_dir_all(home.join("hooks/inbox"))?;
        fs::write(
            checkout.join(".gobby/project.json"),
            json!({
                "id": PROJECT, "name": "synthetic-app",
            })
            .to_string(),
        )?;
        let mut inputs = test_inputs_on(&home, Arc::clone(&pool));
        let hub = inputs.hub;
        let user_home = root.path().join("user-home");
        inputs.user_home = Some(user_home.clone());
        inputs.observer.user_home = user_home.clone();
        fs::write(home.join("machine_id"), hub.to_string())?;
        let coordinator = Arc::clone(&inputs.coordinator);
        let tools = Arc::new(inputs.tools.clone());
        let (config_publisher, config) = config_channel(epoch);
        inputs.observer.config = config.clone();
        let node = matrix::node_checkout(row)?;
        seed(&pool, hub, &checkout, node).await?;
        matrix::install_rules(&pool, row).await?;
        matrix::prepare_checkout(&checkout, row)?;
        let mut extensions = Extensions::default();
        let routes = BTreeMap::from([(HOOKS_FAMILY.to_owned(), RouteBackend::Native)]);
        let gateway = gateway(&routes, None, &mut extensions).context("native gateway policy")?;
        let (served, _, drain, mut parts) =
            inbox_registration_with_extensions(inputs, RouteBackend::Native, extensions).await;
        let transcripts = Arc::new(TranscriptHost::new(Arc::clone(&pool), home.clone()));
        parts.extensions.insert_shared(Arc::clone(&transcripts));
        parts.config = config.clone();
        parts.config_publisher = Arc::clone(&config_publisher);
        let inbox = home.join("hooks/inbox");
        use crate::front_door::hook_execution::lanes::{LaneHandles, fixture_handles};
        let mut handles = LaneHandles {
            transcripts,
            home,
            user_home,
            hub,
            config,
            drain,
            coordinator,
            tools,
            ..fixture_handles(pool, Arc::clone(&parts.publisher))
        };
        if let Some(attention) = attention {
            handles.attention = attention;
        }
        let observation = ReplayObservation::default();
        let lanes = observation
            .bind(handles.clone())
            .announcing_labels(parts.extensions.get());
        parts.extensions.insert(handles);
        parts.extensions.insert(lanes);
        let family = FamilyContext::new(parts);
        served
            .door
            .as_ref()
            .context("production hook door")?
            .bind(&family);
        let hooks = HooksFamily::new(|state: &FamilyContext| state);
        ensure!(
            hooks.default_backend() == RouteBackend::Native,
            "native HooksFamily default"
        );
        Ok(Self {
            served,
            gateway,
            config_publisher,
            inbox,
            hub,
            checkout,
            observation,
            peer,
            _cli: cli,
            _root: root,
            router: hooks.router().with_state(family),
        })
    }

    async fn deliver(&mut self, row: &Value, machine: Uuid) -> Result<(StatusCode, Value)> {
        self.deliver_envelope(row, machine, None).await
    }

    async fn deliver_envelope(
        &mut self,
        row: &Value,
        machine: Uuid,
        envelope_id: Option<&str>,
    ) -> Result<(StatusCode, Value)> {
        let peer = (machine == self.hub).then(|| self.peer.clone());
        self.deliver_request(row, machine, peer, envelope_id).await
    }

    async fn deliver_with_peer(
        &mut self,
        row: &Value,
        machine: Uuid,
        peer: Option<PendingSocketPeer>,
    ) -> Result<(StatusCode, Value)> {
        self.deliver_request(row, machine, peer, None).await
    }

    async fn deliver_request(
        &mut self,
        row: &Value,
        machine: Uuid,
        peer: Option<PendingSocketPeer>,
        envelope_id: Option<&str>,
    ) -> Result<(StatusCode, Value)> {
        let source = row["source"].as_str().context("route source")?;
        let hook = row["hook_type"].as_str().context("route hook type")?;
        let payload = expand_payload(
            &row["payload"],
            self.checkout.to_str().context("checkout path")?,
            &machine.to_string(),
        );
        let request = Request::post("/api/hooks/execute")
            .header("content-type", "application/json")
            .header("x-gobby-user-id", OWNER.to_string())
            .header("x-gobby-machine-id", machine.to_string())
            .header("x-gobby-key-id", "synthetic-key");
        let request = match envelope_id {
            Some(id) => request.header("x-gobby-envelope-id", id),
            None => request,
        };
        let mut request = request.body(Body::from(
            json!({
                "schema_version": 1, "response_capability": "hook-response.v1",
                "source": source, "hook_type": hook, "input_data": payload,
            })
            .to_string(),
        ))?;
        request
            .extensions_mut()
            .insert(Admission::Admitted(Caller::ApiKey {
                user_id: OWNER.to_string(),
                machine_id: machine.to_string(),
                key_id: "synthetic-key".into(),
            }));
        if let Some(peer) = peer {
            request.extensions_mut().insert(peer);
        }
        let response = self.router.call(request).await?;
        let (parts, body) = response.into_parts();
        let bytes = to_bytes(body, usize::MAX).await?;
        Ok((
            parts.status,
            serde_json::from_slice(&bytes).context("hook route JSON")?,
        ))
    }
}

fn expand_payload(value: &Value, checkout: &str, machine: &str) -> Value {
    match value {
        Value::String(text) => json!(
            text.replace("<project>", checkout)
                .replace("<machine>", machine)
        ),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| expand_payload(item, checkout, machine))
                .collect(),
        ),
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, value)| (key.clone(), expand_payload(value, checkout, machine)))
                .collect(),
        ),
        _ => value.clone(),
    }
}

async fn seed(pool: &Pool, hub: Uuid, checkout: &Path, node: Option<(Uuid, &str)>) -> Result<()> {
    let root = checkout.to_str().context("checkout path")?;
    let (node, node_root) = node.unwrap_or((NODE, root));
    pool.transaction::<_, TransactionError, _>(None, async |tx| {
        tx.execute("INSERT INTO users (id, email, name, password_hash) VALUES ($1, 'replay@example.invalid', 'Replay', 'unused')", &[&OWNER]).await?;
        tx.execute("INSERT INTO machines (id, owner_user_id) VALUES ($1, $3), ($2, $3)", &[&hub, &node, &OWNER]).await?;
        tx.execute("INSERT INTO projects (id, name) VALUES ($1, 'synthetic-app')", &[&PROJECT]).await?;
        tx.execute("INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1, $3, $4), ($2, $3, $5)", &[&hub, &node, &PROJECT, &root, &node_root]).await?;
        tx.execute("INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret) VALUES ($1, 1, 'synthetic')", &[&DEPLOYMENT]).await?;
        Ok(())
    }).await?;
    pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
    Ok(())
}

#[test]
fn production_hook_corpus_binds_the_native_route() -> Result<()> {
    let rows = corpus()?;
    let row = rows
        .iter()
        .find(|row| row["id"] == "claude-first-prompt-activates-deferred-session")
        .context("recorded first prompt")?;
    with_hook_database(async |pool| {
        let mut replay = RouteReplay::new(Arc::clone(&pool)).await?;
        let hub = replay.hub;
        let (status, _) = replay.deliver(&row["setup"][0], hub).await?;
        assert_eq!(status, StatusCode::OK, "recorded startup delivery");
        let (status, _) = replay.deliver(row, hub).await?;
        assert_eq!(status, StatusCode::OK, "recorded first prompt delivery");
        let external = row["payload"]["session_id"]
            .as_str()
            .context("recorded session")?;
        let session = pool.get().await?.query_opt(
            "SELECT id FROM sessions WHERE machine_id = $1 AND project_id = $2 AND external_id = $3",
            &[&hub, &PROJECT, &external],
        ).await?;
        assert!(
            session.is_some(),
            "the production route must materialize the recorded session"
        );
        shutdown(Some(replay.served)).await;
        Ok(())
    })
}

/// A new file credited through the native hook door remains editable by its claimant.
#[test]
fn native_door_credits_a_named_codex_patch_to_its_claimed_task() -> Result<()> {
    use gobby_tasks::write::claims::{Claim, ClaimMode, ClaimPath, claim_task};

    const CONVERSATION: &str = "named-patch-control";
    const CALL: &str = "named-patch-call";
    const FILE: &str = "named.txt";

    with_hook_database(async |pool| {
        let mut replay = RouteReplay::new(Arc::clone(&pool)).await?;
        let hub = replay.hub;
        let root = replay.checkout.canonicalize()?;
        ensure!(
            std::process::Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(&root)
                .status()?
                .success(),
            "initialize the fixture checkout"
        );

        let session = Uuid::new_v4();
        let task = Uuid::new_v4();
        let client = pool.get().await?;
        client.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, session_type)
             VALUES ($1, $2, $3, 'codex', $4, 'active', 'terminal')",
            &[&session, &CONVERSATION, &hub, &PROJECT],
        ).await?;
        client.execute(
            "INSERT INTO tasks (id, project_id, title, seq_num) VALUES ($1, $2, 'Named edit', 1)",
            &[&task, &PROJECT],
        ).await?;
        let guard = json!({
            "event": "before_tool",
            "when": "foreign_dirty_edit_conflict",
            "effects": [{"type": "block", "reason": "{{ foreign_dirty_edit_conflict }}"}],
        });
        client.execute(
            "INSERT INTO rule_definitions (id, name, priority, definition_json, enabled, tags, project_id)
             VALUES (gen_random_uuid(), 'fixture-named-edit-ownership', 100, $1, true, '[\"default\"]'::jsonb, $2)",
            &[&guard, &PROJECT],
        ).await?;
        drop(client);
        let task_id = task.to_string();
        claim_task(
            &pool,
            &Claim {
                task_id: &task_id,
                session_id: &session.to_string(),
                mode: ClaimMode::Guarded,
                path: ClaimPath::Agent,
                handed: false,
            },
        )
        .await?;

        let file_path = root.join(FILE);
        let file = file_path.to_str().context("canonical file path")?;
        let add = format!("*** Begin Patch\n*** Add File: {file}\n+named edit\n*** End Patch");
        let mut row = json!({
            "source": "codex", "hook_type": "PreToolUse",
            "payload": {
                "session_id": CONVERSATION, "cwd": "<project>", "machine_id": "<machine>",
                "hook_event_name": "PreToolUse", "tool_name": "apply_patch",
                "tool_use_id": CALL, "tool_input": add,
            },
        });
        let (status, before) = replay.deliver(&row, hub).await?;
        assert_eq!(status, StatusCode::OK, "named patch start");
        assert_ne!(before["hookSpecificOutput"]["permissionDecision"], "deny");
        let started: Value = pool
            .get()
            .await?
            .query_one(
                "SELECT variables FROM session_variables WHERE session_id = $1",
                &[&session],
            )
            .await?
            .try_get(0)?;
        let call_key = format!("codex:{CALL}");
        assert_eq!(started["task_tool_bindings"][&call_key]["pending"], true);
        assert_eq!(started["task_tool_bindings"][&call_key]["task_id"], task_id);
        assert!(started["task_edited_files"][&task_id].is_null());

        fs::write(&file_path, "named edit\n")?;
        row["hook_type"] = json!("PostToolUse");
        row["payload"]["hook_event_name"] = json!("PostToolUse");
        row["payload"]["tool_response"] = json!({"output": "done"});
        let (status, _) = replay.deliver(&row, hub).await?;
        assert_eq!(status, StatusCode::OK, "named patch completion");
        let finished: Value = pool
            .get()
            .await?
            .query_one(
                "SELECT variables FROM session_variables WHERE session_id = $1",
                &[&session],
            )
            .await?
            .try_get(0)?;
        assert_eq!(finished["task_tool_bindings"][&call_key]["pending"], false);
        assert_eq!(finished["task_edited_files"][&task_id], json!([FILE]));
        let checkout = root.to_str().context("canonical checkout path")?;
        let fingerprint =
            gobby_sessions::fingerprint(&file_path)?.context("new file fingerprint")?;
        assert_eq!(
            finished["task_edited_checkout_hashes"][&task_id][checkout][FILE],
            fingerprint
        );

        let unowned_path = root.join("unowned.txt");
        fs::write(&unowned_path, "unowned\n")?;
        let unowned = unowned_path.to_str().context("unowned file path")?;
        let mut follow_up = json!({
            "source": "codex", "hook_type": "PreToolUse",
            "payload": {
                "session_id": CONVERSATION, "cwd": "<project>", "machine_id": "<machine>",
                "hook_event_name": "PreToolUse", "tool_name": "apply_patch",
                "tool_use_id": "unowned-patch-call",
                "tool_input": format!("*** Begin Patch\n*** Update File: {unowned}\n@@\n-unowned\n+changed\n*** End Patch"),
            },
        });
        let (status, unowned) = replay.deliver(&follow_up, hub).await?;
        assert_eq!(status, StatusCode::OK, "unowned patch policy response");
        assert_eq!(unowned["hookSpecificOutput"]["permissionDecision"], "deny");

        follow_up["payload"]["tool_use_id"] = json!("owned-patch-call");
        follow_up["payload"]["tool_input"] = json!(format!(
            "*** Begin Patch\n*** Update File: {file}\n@@\n-named edit\n+changed\n*** End Patch"
        ));
        let (status, owned) = replay.deliver(&follow_up, hub).await?;
        assert_eq!(status, StatusCode::OK, "owned patch policy response");
        assert_ne!(owned["hookSpecificOutput"]["permissionDecision"], "deny");
        shutdown(Some(replay.served)).await;
        Ok(())
    })
}

async fn stored_barrier_epoch(pool: &Pool, poll_ms: i32, revision: i64) -> Result<ConfigEpoch> {
    let key = gobby_core::config::hook_inbox::POLL_KEY;
    let active = json!({
        "desired_values": {},
        "active_values": { (key): poll_ms },
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {},
        "desired_bindings": {},
        "active_bindings": {},
    })
    .to_string();
    pool.get()
        .await?
        .execute(
            "INSERT INTO config_active_state (deployment_token, revision, state)
         VALUES ($1, $2, $3::text::jsonb) ON CONFLICT (deployment_token) DO UPDATE
         SET revision = EXCLUDED.revision, state = EXCLUDED.state",
            &[&DEPLOYMENT, &revision, &active],
        )
        .await?;
    let stored = gobby_runtime::config::active_state(pool, DEPLOYMENT)
        .await
        .map_err(|error| anyhow::anyhow!(error))?
        .context("the stored hook timing epoch")?;
    assert_eq!(stored.revision, revision);
    assert_eq!(
        stored.document.active_values.get(key),
        Some(&json!(poll_ms))
    );
    Ok(ConfigEpoch {
        revision: stored.revision,
        active_values: Arc::new(stored.document.active_values),
    })
}

#[test]
fn stored_invalid_barrier_refuses_native_before_tool_and_gateway_until_restart() -> Result<()> {
    for (poll_ms, available) in [(6000, false), (50, true)] {
        let row = corpus()?
            .into_iter()
            .find(|row| row["id"] == "claude-pre-tool-use")
            .context("recorded before-tool allow case")?;
        with_hook_database(async |pool| {
            let epoch = stored_barrier_epoch(&pool, poll_ms, 1).await?;
            let mut replay = RouteReplay::for_case(Arc::clone(&pool), &row, epoch).await?;
            let hub = replay.hub;
            let session = Uuid::from_u128(303);
            let external = row["payload"]["session_id"]
                .as_str()
                .context("recorded session")?;
            pool.get()
                .await?
                .execute(
                    "INSERT INTO sessions (id, external_id, machine_id, source, project_id)
                 VALUES ($1, $2, $3, 'claude', $4)",
                    &[&session, &external, &hub, &PROJECT],
                )
                .await?;

            let caller = CallContext::new(session.to_string(), Some(PROJECT.to_string()));
            let call = CanonicalCall {
                server: "fixture-server".into(),
                tool: "fixture-tool".into(),
                arguments: Default::default(),
            };
            let envelope_id = "n-1800000000000-timing-fixture";
            let queued = replay.inbox.join(format!("{envelope_id}.json"));
            let payload = serde_json::to_vec(&json!({
                "schema_version": 1,
                "response_capability": "hook-response.v1",
                "source": row["source"],
                "hook_type": row["hook_type"],
                "input_data": expand_payload(
                    &row["payload"], replay.checkout.to_str().context("checkout path")?, &hub.to_string(),
                ),
            }))?;
            fs::write(&queued, &payload)?;
            let hook = replay
                .deliver_envelope(&row, hub, Some(envelope_id))
                .await?;
            let policy = replay.gateway.before(&caller, &call).await;
            if available {
                assert!(
                    hook.0 == StatusCode::OK
                        && hook.1["continue"] == true
                        && matches!(policy, Ok(PolicyOutcome::Allow)),
                    "valid timing must admit both requests: {hook:?}, {policy:?}"
                );
            } else {
                assert!(
                    hook == (
                        StatusCode::SERVICE_UNAVAILABLE,
                        json!({"detail": "HookManager not initialized"})
                    ) && matches!(policy, Err(PolicyError::Unavailable)),
                    "invalid timing must refuse both requests: {hook:?}, {policy:?}"
                );
                assert_eq!(fs::read(&queued)?, payload);
                assert!(
                    !Ledger::new(replay.inbox.clone())
                        .is_processed(envelope_id)
                        .await?
                );
                assert!(
                    replay
                        .config_publisher
                        .reload(|| stored_barrier_epoch(&pool, 50, 2))
                        .await?
                );
                assert_eq!(
                    replay
                        .deliver_envelope(&row, hub, Some(envelope_id))
                        .await?,
                    hook
                );
                assert!(matches!(
                    replay.gateway.before(&caller, &call).await,
                    Err(PolicyError::Unavailable)
                ));
                assert_eq!(fs::read(&queued)?, payload);
            }
            shutdown(Some(replay.served)).await;
            Ok(())
        })?;
    }
    Ok(())
}
