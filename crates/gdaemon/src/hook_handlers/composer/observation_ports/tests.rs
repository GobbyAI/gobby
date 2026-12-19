//! A denied tool call never runs, so its pending Git-operation claim ends with the denial.
//! The denial payload is synthetic: it follows the CLI's documented hook input, and no real
//! payload has been captured.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::PoolSettings;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use gobby_workflows::event::{HookEventType, correlate_hook_lifecycle};
use gobby_workflows::seams::{NodeCheckoutBackend, NodeReadError, NodeReply, NodeRequest};
use serde_json::{Map, Value, json};

use super::*;
use crate::front_door::hook_runtime::git_operation_ownership::{
    GitOperationOwnership, GitOperationScope, HubGitOperationHost,
};
use crate::hook_fact_reads::HookFactReads;
use crate::hook_handlers::observation::permission_denied;
use crate::hook_handlers::session_start::materialize::LifecycleRow;
use crate::hook_handlers::session_start::response::StartEffect;

const HUB: Uuid = Uuid::from_u128(0x26948000_0000_4000_8000_000000000001);
const USER: Uuid = Uuid::from_u128(0x26948000_0000_4000_8000_000000000002);
const PROJECT: Uuid = Uuid::from_u128(0x26948000_0000_4000_8000_000000000003);
const SESSION: Uuid = Uuid::from_u128(0x26948000_0000_4000_8000_000000000004);
const NEIGHBOR: Uuid = Uuid::from_u128(0x26948000_0000_4000_8000_000000000005);
const DENIED: &str = "toolu_denied";
const NEXT: &str = "toolu_next";
const ROOT: &str = "/fixture/checkout";

struct NoCatalog;

impl SessionStartRuntime for NoCatalog {
    fn schedule_compact_continuation<'a>(&'a self, _: &'a LifecycleRow) -> StartEffect<'a> {
        panic!("a denial schedules no continuation")
    }

    fn resolve_model<'a>(&'a self, _: SessionSource, _: &'a str) -> BoxFut<'a, Option<String>> {
        panic!("a denial resolves no model")
    }
}

struct NoUsage;

impl UsageBroadcast for NoUsage {
    fn publish<'a>(&'a self, _: WakeBinding<'a>, _: Option<&'a str>) -> BoxFut<'a, ()> {
        panic!("a denial publishes no usage")
    }
}

struct NoNode;

impl NodeCheckoutBackend for NoNode {
    fn read(&mut self, _: Uuid, _: NodeRequest) -> Result<NodeReply, NodeReadError> {
        Err(NodeReadError::TransportClosed)
    }
}

fn external(session: Uuid) -> &'static str {
    if session == SESSION {
        "denied-owner"
    } else {
        "denied-neighbor"
    }
}

fn database() -> anyhow::Result<RunDatabase> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    anyhow::ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let identity = schema_identity();
    Ok(start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?)
}

/// Two live sessions of one machine and project, the first holding `entries`.
async fn seed(pool: &Pool, entries: &Value) -> anyhow::Result<()> {
    let client = pool.get().await?;
    client
        .execute(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1, 'denied@example.invalid', 'Fixture', 'unused')",
            &[&USER],
        )
        .await?;
    client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
            &[&HUB, &USER],
        )
        .await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'denied-fixture')",
            &[&PROJECT],
        )
        .await?;
    for session in [SESSION, NEIGHBOR] {
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
                 VALUES ($1, $2, $3, 'claude', $4, 'active')",
                &[&session, &external(session), &HUB, &PROJECT],
            )
            .await?;
    }
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
            &[&SESSION, &json!({"git_operation_ownership": entries})],
        )
        .await?;
    Ok(())
}

fn run(
    entries: Value,
    body: impl AsyncFnOnce(Arc<Pool>) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let database = database()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Arc::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 4,
                    application_name: "gobby-gdaemon-denied-git-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?);
            seed(&pool, &entries).await?;
            body(pool).await
        })
}

async fn entries(pool: &Pool) -> anyhow::Result<Value> {
    Ok(pool
        .get()
        .await?
        .query_one(
            "SELECT variables -> 'git_operation_ownership' FROM session_variables
             WHERE session_id = $1",
            &[&SESSION],
        )
        .await?
        .try_get(0)?)
}

fn pending(call: &str, previous: Value) -> Value {
    json!({
        "call_id": call, "pending": true, "started_at": 1.5, "before": null,
        "before_hashes": {}, "continuing": previous.is_object(), "previous": previous,
    })
}

/// One denial as the adapter hands it on: the payload's call id fills the lifecycle fields.
fn denial(call: Option<&str>, session: Option<Uuid>) -> HookEvent {
    let mut data = json!({
        "tool_name": "Bash", "tool_input": {"command": "git merge topic"}, "reason": "denied",
    });
    if let Some(call) = call {
        data["tool_use_id"] = json!(call);
    }
    let mut metadata = Map::new();
    if let Some(session) = session {
        metadata.insert("_platform_session_id".into(), json!(session.to_string()));
    }
    let mut event = HookEvent {
        event_type: HookEventType::PermissionDenied,
        session_id: external(session.unwrap_or(SESSION)).to_owned(),
        source: SessionSource::Claude,
        timestamp: time::OffsetDateTime::UNIX_EPOCH,
        data: data.as_object().cloned().unwrap_or_default(),
        machine_id: Some(HUB.to_string()),
        cwd: None,
        user_id: None,
        project_id: Some(PROJECT.to_string()),
        task_id: None,
        workflow_id: None,
        metadata,
        lifecycle: Default::default(),
    };
    correlate_hook_lifecycle(&mut event);
    event
}

/// Handle one denial through the native ports, admitted as `bound`.
async fn deny(pool: &Pool, mut event: HookEvent, bound: Option<Uuid>) -> anyhow::Result<()> {
    let status: StatusSink = Arc::new(|_| {});
    let rows = HookRows::new(pool, &status, None, HUB);
    let ports = NativeObservation {
        pool,
        rows: &rows,
        status: &status,
        binding: bound.map(|session| WakeBinding {
            session,
            scope: HookMutationScope {
                machine_id: HUB,
                project_id: PROJECT,
            },
            source: "claude",
            external_id: external(session),
        }),
        models: &NoCatalog,
        usage: &NoUsage,
    };
    permission_denied(&mut event, &ports).await?;
    Ok(())
}

/// A denial that must leave the first session's claim exactly as it was.
fn keeps_the_claim(event: HookEvent, bound: Option<Uuid>) -> anyhow::Result<()> {
    let held = json!({ROOT: pending(DENIED, Value::Null)});
    run(held.clone(), async |pool| {
        deny(&pool, event, bound).await?;
        assert_eq!(entries(&pool).await?, held);
        Ok(())
    })
}

fn checkout(root: &Path) -> anyhow::Result<()> {
    std::fs::create_dir(root.join(".gobby"))?;
    std::fs::write(
        root.join(".gobby/project.json"),
        json!({"id": PROJECT}).to_string(),
    )?;
    let status = Command::new("git")
        .current_dir(root)
        .args(["init", "-q", "-b", "main"])
        .status()?;
    anyhow::ensure!(status.success(), "git init failed");
    Ok(())
}

#[test]
fn a_denied_call_releases_its_claim_so_the_next_git_call_begins() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    checkout(&root)?;
    let root = root
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("the checkout path is not UTF-8"))?;
    run(json!({}), async |pool| {
        let deadline = Instant::now() + Duration::from_secs(30);
        let reads = HookFactReads::new(
            Arc::clone(&pool),
            EpochScope::Local,
            PROJECT,
            SESSION,
            Some(HUB),
            deadline,
            || NoNode,
        );
        let scope = GitOperationScope {
            session_id: SESSION,
            machine_id: HUB,
        };
        let host = HubGitOperationHost::new(Arc::clone(&pool), &reads, scope, deadline);
        let git = GitOperationOwnership::new(&host);
        git.begin_git_operation_call(scope, DENIED, &[root]).await?;
        assert_eq!(entries(&pool).await?[root]["call_id"], json!(DENIED));

        deny(&pool, denial(Some(DENIED), Some(SESSION)), Some(SESSION)).await?;

        let next = git.begin_git_operation_call(scope, NEXT, &[root]).await;
        assert_eq!(next, Ok(()), "the denied call still holds the checkout");
        assert_eq!(entries(&pool).await?[root]["call_id"], json!(NEXT));
        Ok(())
    })
}

#[test]
fn a_denied_continuation_restores_the_operation_it_continued() -> anyhow::Result<()> {
    let merge = json!({
        "call_id": "toolu_merge", "identity": "merge-identity", "started_at": 1.5, "hashes": {},
    });
    let claims = json!({ROOT: pending(DENIED, merge.clone())});
    run(claims, async |pool| {
        deny(&pool, denial(Some(DENIED), Some(SESSION)), Some(SESSION)).await?;
        assert_eq!(entries(&pool).await?, json!({ROOT: merge}));
        Ok(())
    })
}

#[test]
fn a_denial_of_another_call_keeps_the_claim() -> anyhow::Result<()> {
    keeps_the_claim(denial(Some(NEXT), Some(SESSION)), Some(SESSION))
}

#[test]
fn a_denial_in_another_session_keeps_the_claim() -> anyhow::Result<()> {
    keeps_the_claim(denial(Some(DENIED), Some(NEIGHBOR)), Some(NEIGHBOR))
}

#[test]
fn a_denial_naming_a_session_it_is_not_bound_to_keeps_the_claim() -> anyhow::Result<()> {
    keeps_the_claim(denial(Some(DENIED), Some(SESSION)), Some(NEIGHBOR))
}

#[test]
fn a_denial_without_a_call_id_keeps_the_claim() -> anyhow::Result<()> {
    keeps_the_claim(denial(None, Some(SESSION)), Some(SESSION))
}

#[test]
fn a_denial_without_a_bound_session_keeps_the_claim() -> anyhow::Result<()> {
    keeps_the_claim(denial(Some(DENIED), None), None)
}
