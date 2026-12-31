use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use gobby_agents::effects::{DeliveryStage, MachineEffects, WorkspaceMerge, WorkspaceMode};
use gobby_core::admission::Caller;
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::postgres_pool::Pool;
use gobby_core::write_fence::WriteFence;
use gobby_daemon::agent_effects::AgentEffects;
use gobby_daemon::node_commands::{CommandFrame, MergeResult, OkReply, ReplyFrame, ReplyResult};
use gobby_daemon::nodes::HubNodes;
use gobby_daemon::nodes::registry::{CommandReceiver, Registry};
use serde_json::{Value, json};
use tokio_postgres::Client;
use uuid::{Uuid, uuid};

use crate::cron_fixture::TestDb;

const PROJECT: Uuid = uuid!("b4481904-7270-4b2d-af72-4b5ce8bf119a");
const LOCAL: Uuid = uuid!("87a74ce1-9d33-469a-b5dc-22b0a940e11f");
const REMOTE: Uuid = uuid!("5e3a1c4d-0b6f-4f0e-9a51-2d7c8e9f0a1b");
const OWNER: Uuid = uuid!("326fbe4c-eacf-4b4d-b3d0-cac0bdf60ab2");
const FOREIGN: Uuid = uuid!("7b2e4d6f-8a1c-4e3b-9d5f-0c2a4e6b8d1f");
const PARENT: Uuid = uuid!("aafdb44d-3b57-4685-94e5-9b2f91529e90");
const WORKTREE: Uuid = uuid!("d0d00000-0000-4000-8000-000000000001");
const TWIN: Uuid = uuid!("d0d00000-0000-4000-8000-000000000002");
const CLONE: Uuid = uuid!("c0c00000-0000-4000-8000-000000000001");
const CORPUS: &str = "../../tests/contracts/checkouts_remote/cases/";

fn materialize(value: &Value) -> Result<Value> {
    let mut text = value.to_string();
    for (marker, id) in [
        ("@project@", PROJECT),
        ("@local-machine@", LOCAL),
        ("@remote-machine@", REMOTE),
        ("@parent@", PARENT),
        ("@worktree:main@", WORKTREE),
        ("@worktree:twin@", TWIN),
        ("@clone:main@", CLONE),
    ] {
        text = text.replace(marker, &id.to_string());
    }
    Ok(serde_json::from_str(&text)?)
}

async fn seed(client: &Client, input: &Value, hub_owner: Uuid) -> Result<()> {
    client
        .execute(
            "INSERT INTO users(id, email, name, password_hash) VALUES
             ($1, 'merge-owner@example.invalid', 'Owner', 'fixture'),
             ($2, 'merge-foreign@example.invalid', 'Foreign', 'fixture')",
            &[&OWNER, &FOREIGN],
        )
        .await?;
    client
        .execute(
            "INSERT INTO machines(id, hostname, owner_user_id) VALUES
             ($1, 'local', $3), ($2, 'remote', $4)",
            &[&LOCAL, &REMOTE, &hub_owner, &OWNER],
        )
        .await?;
    client
        .execute(
            "INSERT INTO projects(id, name) VALUES ($1, 'Synthetic merge project')",
            &[&PROJECT],
        )
        .await?;
    if input["seed"]["remote_checkout"] != false {
        let root = format!("/node-only/{REMOTE}/checkout");
        client
            .execute(
                "INSERT INTO project_checkouts(machine_id, project_id, root_path) VALUES ($1, $2, $3)",
                &[&REMOTE, &PROJECT, &root],
            )
            .await?;
    }
    client
        .execute(
            "INSERT INTO sessions(id, external_id, machine_id, source, project_id, status)
             VALUES ($1, 'remote-merge-fixture', $2, 'test', $3, 'active')",
            &[&PARENT, &LOCAL, &PROJECT],
        )
        .await?;
    for (table, name, id) in [
        ("worktrees", "main", WORKTREE),
        ("worktrees", "twin", TWIN),
        ("clones", "main", CLONE),
    ] {
        let Some(row) = input["seed"][table].get(name) else {
            continue;
        };
        let path = format!("/node-only/{REMOTE}/{table}/{name}");
        let default_branch = format!("synthetic/{name}");
        let branch = row
            .get("branch")
            .map_or(Some(default_branch.as_str()), Value::as_str);
        let base = row.get("base_branch").map_or(Some("main"), Value::as_str);
        let params: &[&(dyn tokio_postgres::types::ToSql + Sync)] =
            &[&id, &PROJECT, &REMOTE, &branch, &base, &path];
        let insert = match table {
            "worktrees" => {
                "INSERT INTO worktrees(id, project_id, machine_id, branch_name, base_branch, worktree_path)
                 VALUES ($1, $2, $3, $4, $5, $6)"
            }
            _ => {
                "INSERT INTO clones(id, project_id, machine_id, branch_name, base_branch, clone_path, remote_url)
                 VALUES ($1, $2, $3, $4, $5, $6, 'https://example.invalid/fixture.git')"
            }
        };
        client.execute(insert, params).await?;
    }
    Ok(())
}

fn context(pool: Arc<Pool>, nodes: Arc<HubNodes>, home: &std::path::Path) -> FamilyContext {
    let mut extensions = Extensions::new();
    let effects: Arc<dyn MachineEffects> = Arc::new(AgentEffects::new(
        home.to_path_buf(),
        Some(nodes),
        Arc::clone(&pool),
    ));
    extensions.insert(effects);
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(pool),
        config,
        home: home.to_path_buf(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    })
}

#[derive(Clone, Copy, Debug)]
enum Guard {
    None,
    WrongReply,
    MissingSha,
    InvalidSha,
    StaleBeforeSend,
    RevokedBeforeSend,
    ReboundBeforeReply,
    SettlementWriteFails,
    UnsafeTarget,
    ForeignRoot,
    OwnerNodeKey,
    OwnerOtherProject,
}

fn peer_reply(frame: &Value, result: &Value, guard: Guard) -> Result<ReplyFrame> {
    let result = if matches!(guard, Guard::WrongReply) {
        ReplyResult::Empty(serde_json::from_value(json!({}))?)
    } else {
        let mut merge: MergeResult = serde_json::from_value(result.clone())?;
        match guard {
            Guard::MissingSha => merge.merge_sha = None,
            Guard::InvalidSha => merge.target_head_sha = Some("invalid".into()),
            _ => {}
        }
        ReplyResult::Merge(merge)
    };
    Ok(ReplyFrame::Ok(OkReply {
        frame_type: serde_json::from_value(json!("reply"))?,
        v: frame["v"].as_u64().context("command version")?,
        request_id: frame["request_id"].as_str().context("request id")?.into(),
        ok: serde_json::from_value(json!(true))?,
        result,
    }))
}

async fn call_with_peer(
    context: &FamilyContext,
    input: &Value,
    mut peer: Option<CommandReceiver>,
    db: &TestDb,
    guard: Guard,
    registry: &Registry,
) -> Result<(Value, Vec<Value>)> {
    let args = materialize(&input["args"])?;
    let tool = input["tool"].as_str().context("tool name")?;
    let owner = if input["caller"] == "foreign" {
        FOREIGN
    } else {
        OWNER
    };
    let caller = Caller::ApiKey {
        user_id: owner.to_string(),
        machine_id: if matches!(guard, Guard::OwnerNodeKey) {
            REMOTE.to_string()
        } else {
            LOCAL.to_string()
        },
        key_id: Uuid::nil().to_string(),
    };
    let server = if tool == "merge_clone" {
        "gobby-clones"
    } else {
        "gobby-worktrees"
    };
    let project = if matches!(guard, Guard::OwnerOtherProject) {
        db.other_project
    } else {
        PROJECT
    };
    let call = gobby_agents::mcp::call(context, project, &caller, server, tool, &args);
    tokio::pin!(call);
    let mut frames = Vec::new();
    let result = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let Some(receiver) = peer.as_mut() else {
                break Ok::<_, anyhow::Error>(call.as_mut().await);
            };
            tokio::select! {
                biased;
                frame = receiver.recv() => {
                    let Some(frame) = frame else {
                        peer = None;
                        continue;
                    };
                    ensure!(matches!(&frame, CommandFrame::Merge(_)), "unexpected frame {frame:?}");
                    let frame = serde_json::to_value(frame)?;
                    frames.push(json!({
                        "machine_id": REMOTE,
                        "command": frame["command"],
                        "payload": frame["payload"],
                    }));
                    ensure!(frames.len() == 1, "second merge frame within one call");
                    if input["script"]["code"] == "node_reply_lost" {
                        drop(peer.take());
                        let (replacement, _shutdown, replacement_peer) = registry.register(REMOTE);
                        ensure!(registry.mark_live(REMOTE, replacement));
                        peer = Some(replacement_peer);
                    } else {
                        if matches!(guard, Guard::ReboundBeforeReply) {
                            rotate_lease(db).await?;
                        }
                        if matches!(guard, Guard::SettlementWriteFails) {
                            db.client
                                .batch_execute(
                                    "ALTER TABLE worktrees ADD CONSTRAINT reject_merge_settlement \
                                     CHECK (status IS DISTINCT FROM 'merged') NOT VALID",
                                )
                                .await?;
                        }
                        receiver.resolve(peer_reply(&frame, &input["script"]["result"], guard)?);
                    }
                }
                result = &mut call => break Ok(result),
            }
        }
    })
    .await
    .context("bounded merge call")??
    .unwrap_or_else(|error| gobby_core::domain_error::mcp::error_result(&error));
    Ok((result, frames))
}

async fn rotate_lease(db: &TestDb) -> Result<()> {
    db.client
        .execute(
            "UPDATE deployment_runtime SET fencing_epoch=2 WHERE deployment_token='cron-job-fence'",
            &[],
        )
        .await?;
    db.pool.rebind_fence(WriteFence::new("cron-job-fence", 2));
    Ok(())
}

async fn snapshot(client: &Client) -> Result<Value> {
    let row = client
        .query_one(
            "SELECT jsonb_build_object(
                'worktrees', COALESCE((SELECT jsonb_agg(
                    to_jsonb(w) - ARRAY(SELECT jsonb_object_keys(to_jsonb(w)) EXCEPT
                        SELECT unnest(ARRAY['id', 'project_id', 'machine_id', 'branch_name',
                            'base_branch', 'status', 'worktree_path', 'cleanup_after', 'merged_at']))
                    ORDER BY id) FROM worktrees w WHERE project_id=$1), '[]'::jsonb),
                'clones', COALESCE((SELECT jsonb_agg(
                    to_jsonb(c) - ARRAY(SELECT jsonb_object_keys(to_jsonb(c)) EXCEPT
                        SELECT unnest(ARRAY['id', 'project_id', 'machine_id', 'branch_name',
                            'base_branch', 'status', 'clone_path', 'cleanup_after']))
                    ORDER BY id) FROM clones c WHERE project_id=$1), '[]'::jsonb),
                'sessions', (SELECT jsonb_agg(jsonb_build_object('id', id, 'machine_id', machine_id,
                    'workspace_path', workspace_path, 'workspace_generation', workspace_generation))
                    FROM sessions WHERE id=$2))",
            &[&PROJECT, &PARENT],
        )
        .await?;
    Ok(row.get(0))
}

async fn run_case(db: &TestDb, case: &Value, guard: Guard) -> Result<()> {
    let mut input = case["input"].clone();
    let client = &db.client;
    if matches!(guard, Guard::UnsafeTarget) {
        input["args"]["target_branch"] = json!("--unsafe-option");
    }
    if matches!(guard, Guard::ForeignRoot) {
        input["seed"]["remote_checkout"] = json!(false);
    }
    let hub_owner = if matches!(guard, Guard::OwnerNodeKey) {
        FOREIGN
    } else {
        OWNER
    };
    seed(client, &input, hub_owner).await?;
    if matches!(guard, Guard::ForeignRoot) {
        let root = format!("/node-only/{REMOTE}/checkout");
        client
            .execute(
                "INSERT INTO project_checkouts(machine_id, project_id, root_path) VALUES ($1, $2, $3)",
                &[&REMOTE, &db.other_project, &root],
            )
            .await?;
    }
    let before = snapshot(client).await?;
    let pool = Arc::clone(&db.pool);
    let temp = tempfile::tempdir()?;
    std::fs::write(temp.path().join("machine_id"), LOCAL.to_string())?;
    let nodes = Arc::new(HubNodes {
        db: Arc::clone(&pool),
        registry: Registry::default(),
        timing: Default::default(),
    });
    let offline = input["script"]["code"] == "node_offline";
    let (connection, _shutdown, peer) = nodes.registry.register(REMOTE);
    if !offline {
        ensure!(nodes.registry.mark_live(REMOTE, connection));
    }
    let context = context(pool, Arc::clone(&nodes), temp.path());
    let capture = db.pool.capture_fence();
    match guard {
        Guard::StaleBeforeSend => rotate_lease(db).await?,
        Guard::RevokedBeforeSend => db.pool.revoke_fence(),
        _ => {}
    }
    let (result, frames) = capture
        .scope(call_with_peer(
            &context,
            &input,
            (!offline).then_some(peer),
            db,
            guard,
            &nodes.registry,
        ))
        .await?;

    if !matches!(
        guard,
        Guard::None | Guard::OwnerNodeKey | Guard::OwnerOtherProject
    ) {
        let expected_count = usize::from(matches!(
            guard,
            Guard::WrongReply
                | Guard::MissingSha
                | Guard::InvalidSha
                | Guard::ReboundBeforeReply
                | Guard::SettlementWriteFails
        ));
        let (code, stage) = match guard {
            Guard::WrongReply | Guard::MissingSha | Guard::InvalidSha => {
                ("invalid_reply", Some("partial"))
            }
            Guard::ReboundBeforeReply => ("write_authority_lost", Some("partial")),
            Guard::SettlementWriteFails => ("workspace_settlement_failed", Some("partial")),
            Guard::StaleBeforeSend | Guard::RevokedBeforeSend => {
                ("write_authority_lost", Some("none"))
            }
            Guard::UnsafeTarget => ("invalid_request", Some("none")),
            Guard::ForeignRoot => ("checkout_unresolved", None),
            Guard::None | Guard::OwnerNodeKey | Guard::OwnerOtherProject => unreachable!(),
        };
        ensure!(
            result["success"] == false
                && result["error_code"] == code
                && result.get("stage") == stage.map(Value::from).as_ref(),
            "{guard:?}: expected {code}/{stage:?}, got {result}"
        );
        ensure!(
            stage != Some("partial") || result.get("merged").is_none(),
            "{guard:?}: the merge outcome is unconfirmed: {result}"
        );
        ensure!(
            frames.len() == expected_count,
            "{guard:?}: {frames:?}, response {result}"
        );
        ensure!(
            snapshot(client).await? == before,
            "{guard:?}: refusal changed a row"
        );
        return Ok(());
    }

    let mut expected_result = materialize(&case["expect"]["result"])?;
    if let Some(error) = expected_result["error"].as_str()
        && error.contains("@uuid:1@")
    {
        let field = if input["tool"] == "merge_clone" {
            "clone_id"
        } else {
            "worktree_id"
        };
        let reference = input["args"][field].as_str().context("unknown reference")?;
        expected_result["error"] = json!(error.replace("@uuid:1@", reference));
    }
    ensure!(
        result == expected_result,
        "expected response {expected_result}, got {result}"
    );
    let mut expected_frames = materialize(&case["expect"]["frames"])?;
    let expected_frames = expected_frames.as_array_mut().context("expected frames")?;
    for frame in expected_frames.iter_mut() {
        // This timeout is a hub-side setting. It is absent from the serialized command.
        ensure!(
            frame.as_object_mut().context("frame")?.remove("timeout_ms") == Some(json!(250000))
        );
    }
    if offline {
        // The recording reports a send attempt. The registry has no live recipient.
        expected_frames.clear();
    }
    ensure!(
        frames.as_slice() == expected_frames.as_slice(),
        "expected frames {expected_frames:?}, got {frames:?}"
    );

    let mut rows = snapshot(client).await?;
    for kind in ["worktrees", "clones"] {
        for row in rows[kind].as_array_mut().context("checkout rows")? {
            for field in ["cleanup_after", "merged_at"] {
                if row[field].is_string() {
                    row[field] = json!("<datetime>");
                }
            }
        }
    }
    let expected_rows = materialize(&case["expect"]["rows"])?;
    ensure!(
        rows == expected_rows,
        "expected rows {expected_rows}, got {rows}"
    );
    Ok(())
}

async fn replay(shard: &str, select: impl Fn(&str) -> bool, expected_count: usize) -> Result<()> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(CORPUS)
        .join(shard);
    let cases: Value = serde_json::from_slice(&std::fs::read(path)?)?;
    let mut failures = Vec::new();
    let mut count = 0;
    for case in cases["cases"].as_array().context("recorded merge cases")? {
        let id = case["id"].as_str().context("case id")?;
        if !select(id) {
            continue;
        }
        count += 1;
        let db = TestDb::open().await?.context("isolated remote-merge hub")?;
        let outcome = run_case(&db, case, Guard::None).await;
        db.close().await?;
        if let Err(error) = outcome {
            failures.push(format!("{id}: {error:#}"));
        }
    }
    ensure!(
        count == expected_count,
        "expected {expected_count} cases, found {count}"
    );
    ensure!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}

#[tokio::test]
async fn remote_merge_checks_authority_and_replies() -> Result<()> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(CORPUS)
        .join("remote_merge.json");
    let cases: Value = serde_json::from_slice(&std::fs::read(path)?)?;
    let case = cases["cases"]
        .as_array()
        .context("recorded merge cases")?
        .iter()
        .find(|case| case["id"] == "merge-node-worktree-merged-marks-the-row-merged")
        .context("recorded successful worktree merge")?;
    let mut failures = Vec::new();
    for guard in [
        Guard::WrongReply,
        Guard::MissingSha,
        Guard::InvalidSha,
        Guard::StaleBeforeSend,
        Guard::RevokedBeforeSend,
        Guard::ReboundBeforeReply,
        Guard::SettlementWriteFails,
        Guard::UnsafeTarget,
        Guard::ForeignRoot,
        Guard::OwnerNodeKey,
        Guard::OwnerOtherProject,
    ] {
        let db = TestDb::open().await?.context("isolated remote-merge hub")?;
        let outcome = run_case(&db, case, guard).await;
        db.close().await?;
        if let Err(error) = outcome {
            failures.push(format!("{guard:?}: {error:#}"));
        }
    }
    ensure!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}

#[tokio::test]
async fn remote_merge_corpus() -> Result<()> {
    replay("remote_merge.json", |_| true, 14).await
}

#[tokio::test]
async fn remote_merge_routing_and_references() -> Result<()> {
    let routing = replay("routing_code.json", |id| id.contains("-on-merge-"), 2).await;
    let references = replay("reference.json", |id| id.starts_with("ref-merge-"), 7).await;
    ensure!(
        routing.is_ok() && references.is_ok(),
        "routing: {routing:?}\nreferences: {references:?}"
    );
    Ok(())
}

#[tokio::test]
async fn remote_merge_waits_250000_ms_for_node_reply() -> Result<()> {
    let db = TestDb::open().await?.context("isolated remote-merge hub")?;
    let outcome = assert_reply_deadline(&db.pool).await;
    db.close().await?;
    outcome
}

async fn assert_reply_deadline(pool: &Arc<Pool>) -> Result<()> {
    let nodes = Arc::new(HubNodes {
        db: Arc::clone(pool),
        registry: Registry::default(),
        timing: Default::default(),
    });
    let (connection, _shutdown, mut peer) = nodes.registry.register(REMOTE);
    ensure!(nodes.registry.mark_live(REMOTE, connection));
    let home = tempfile::tempdir()?;
    let effects = AgentEffects::new(home.path().to_path_buf(), Some(nodes), Arc::clone(pool));
    let mut request = effects.workspace_merge(
        REMOTE,
        WorkspaceMerge {
            project_id: PROJECT.to_string(),
            mode: WorkspaceMode::Worktree,
            path: format!("/node-only/{REMOTE}/worktrees/main"),
            branch_name: "synthetic/main".into(),
            target_branch: "main".into(),
            source_root: format!("/node-only/{REMOTE}/checkout"),
        },
    );
    let started = tokio::time::Instant::now();
    tokio::select! {
        frame = peer.recv() => ensure!(matches!(frame, Some(CommandFrame::Merge(_)))),
        result = &mut request => anyhow::bail!("merge ended before sending: {result:?}"),
        () = tokio::time::sleep(Duration::from_secs(1)) => anyhow::bail!("merge did not enqueue"),
    }

    tokio::time::pause();
    let outcome = async {
        // Bound the wait on both sides of the deadline. Allow for the live first poll and
        // Tokio's millisecond timer rounding.
        let before = started + Duration::from_millis(249_990);
        let after = started + Duration::from_millis(250_010);
        tokio::time::advance(before.saturating_duration_since(tokio::time::Instant::now())).await;
        tokio::select! {
            biased;
            result = &mut request => anyhow::bail!("merge ended before 250000 ms: {result:?}"),
            () = tokio::task::yield_now() => {}
        }
        tokio::time::advance(after.saturating_duration_since(tokio::time::Instant::now())).await;
        tokio::select! {
            biased;
            result = &mut request => Ok(result),
            () = tokio::task::yield_now() => anyhow::bail!("merge still waits after 250000 ms"),
        }
    }
    .await;
    tokio::time::resume();
    let result = outcome?;
    ensure!(
        matches!(result, Err(ref failure) if failure.code == "node_reply_lost"
            && failure.stage == Some(DeliveryStage::Partial)),
        "expected uncertain delivery after the deadline, got {result:?}"
    );
    Ok(())
}
