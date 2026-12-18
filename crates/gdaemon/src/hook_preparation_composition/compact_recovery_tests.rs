use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use gobby_core::{
    hook_ledger::EpochScope,
    postgres_pool::{Pool, PoolSettings},
};
use gobby_ingress::{
    pipeline::ordering::SessionPreparation,
    sessions::{coordinator::SessionCoordinator, preparation::CoordinatedPreparation},
};
use gobby_sessions::{
    hook_rows::{HookExternalSession, HookRows},
    mutate::StatusSink,
};
use gobby_workflows::{
    engine::driver::PassProject,
    event::{HookEvent, HookEventType},
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::tests::{GateChecks, MACHINE, PROJECT, RemainingEffects, database, event, seed};
use super::{ComposedPreparationOwner, HookPreparationOwner};

const CANONICAL: Uuid = Uuid::from_u128(0x4121);
const GHOST: Uuid = Uuid::from_u128(0x4122);
const FOREIGN: Uuid = Uuid::from_u128(0x4123);
const UNCONFINED: Uuid = Uuid::from_u128(0x4124);
const AWAY: Uuid = Uuid::from_u128(0x4125);
const INTERACTION_OWNER: Uuid = Uuid::from_u128(0x4126);
const MESSAGE_OWNER: Uuid = Uuid::from_u128(0x4127);
const CANONICAL_EXTERNAL: &str = "compact-original";
const OBSERVED_EXTERNAL: &str = "compact-observed";

fn with_compact_hub(test: impl AsyncFnOnce(&Pool) -> anyhow::Result<()>) -> anyhow::Result<()> {
    let db = database()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                db.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-compact-recovery-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            seed(&pool).await?;
            pool.get()
                .await?
                .execute(
                    "INSERT INTO projects (id, name) VALUES ($1, 'compact-recovery-away')",
                    &[&AWAY],
                )
                .await?;
            seed_compact(&pool, CANONICAL, PROJECT, "awaiting_handoff", None).await?;
            test(&pool).await
        })
}

fn process_context() -> Value {
    json!({"parent_pid": 424242, "parent_create_time": 1700000000.25})
}

async fn seed_compact(
    pool: &Pool,
    id: Uuid,
    project: Uuid,
    status: &str,
    transcript_path: Option<&str>,
) -> anyhow::Result<()> {
    let external = if id == CANONICAL {
        CANONICAL_EXTERNAL.to_owned()
    } else {
        id.to_string()
    };
    pool.get()
        .await?
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status,
            terminal_context, transcript_path, transcript_processed, created_at)
         VALUES ($1, $2, $3, 'claude', $4, $5, $6, $7, true, '2026-01-01T00:00:00Z')",
            &[
                &id,
                &external,
                &MACHINE,
                &project,
                &status,
                &process_context(),
                &transcript_path,
            ],
        )
        .await?;
    Ok(())
}

async fn compact_state(pool: &Pool, id: Uuid) -> anyhow::Result<Option<Value>> {
    let result = pool
        .get()
        .await?
        .query_opt("SELECT to_jsonb(s) FROM sessions s WHERE s.id = $1", &[&id])
        .await?;
    Ok(result.map(|row| row.get(0)))
}

async fn prepare(rows: &HookRows<'_>, pool: &Pool, external: &str) -> HookEvent {
    let coordinator = SessionCoordinator::default();
    let sessions = HookPreparationOwner::new(
        pool,
        rows,
        &coordinator,
        MACHINE,
        PassProject::Project(PROJECT),
    );
    let mut remaining = RemainingEffects::default();
    remaining.allow = true;
    let owner = ComposedPreparationOwner::new(sessions, &remaining);
    let machine = MACHINE.to_string();
    let preparation = CoordinatedPreparation {
        coordinator: &coordinator,
        hub_machine: &machine,
        owner: &owner,
        terminal: &GateChecks,
        managed: &GateChecks,
        refs: None,
    };
    let mut event = event(CANONICAL, HookEventType::BeforeTool);
    event.session_id = external.into();
    event.metadata.remove("_platform_session_id");
    event
        .data
        .insert("terminal_context".into(), process_context());
    let result = preparation
        .prepare(
            &mut event,
            EpochScope::Local,
            None,
            Instant::now() + Duration::from_secs(5),
            &mut None,
        )
        .await;
    assert_eq!(result, Ok(None));
    event
}

#[test]
fn compact_recovery_projects_the_canonical_id_and_preserves_unowned_history() -> anyhow::Result<()>
{
    with_compact_hub(async |pool| {
        seed_compact(pool, GHOST, PROJECT, "active", None).await?;
        seed_compact(pool, FOREIGN, AWAY, "expired", None).await?;
        seed_compact(
            pool,
            UNCONFINED,
            PROJECT,
            "expired",
            Some("/unconfined/compact.jsonl"),
        )
        .await?;
        seed_compact(pool, INTERACTION_OWNER, PROJECT, "expired", None).await?;
        seed_compact(pool, MESSAGE_OWNER, PROJECT, "expired", None).await?;
        let conn = pool.get().await?;
        conn.execute(
            "INSERT INTO pending_interactions (id, session_id, kind, provider, payload_json)
             VALUES (gen_random_uuid(), $1, 'synthetic', 'claude', '{}'::jsonb)",
            &[&INTERACTION_OWNER],
        )
        .await?;
        conn.execute(
            "INSERT INTO inter_session_messages (id, from_session, to_session, content, sent_at)
             VALUES (gen_random_uuid(), $1, $2, 'synthetic message', CURRENT_TIMESTAMP)",
            &[&CANONICAL, &MESSAGE_OWNER],
        )
        .await?;
        drop(conn);
        let foreign_before = compact_state(pool, FOREIGN).await?;
        let path_before = compact_state(pool, UNCONFINED).await?;
        let interaction_before = compact_state(pool, INTERACTION_OWNER).await?;
        let message_before = compact_state(pool, MESSAGE_OWNER).await?;
        let status: StatusSink = Arc::new(|_| {});
        let rows = HookRows::new(pool, &status, None, MACHINE);
        let result = prepare(&rows, pool, OBSERVED_EXTERNAL).await;

        assert_eq!(result.session_id, CANONICAL_EXTERNAL);
        assert_eq!(
            result.metadata["_observed_external_id"],
            json!(OBSERVED_EXTERNAL)
        );
        assert_eq!(result.metadata["_platform_session_id"], json!(CANONICAL));
        assert_eq!(result.metadata.get("_session_resolution_error"), None);
        let stored = compact_state(pool, CANONICAL).await?.unwrap();
        assert_eq!(stored["external_id"], json!(CANONICAL_EXTERNAL));
        assert_eq!(stored["status"], json!("active"));
        assert_eq!(stored["transcript_processed"], json!(false));
        assert_eq!(compact_state(pool, GHOST).await?, None);
        assert_eq!(compact_state(pool, FOREIGN).await?, foreign_before);
        assert_eq!(compact_state(pool, UNCONFINED).await?, path_before);
        assert_eq!(
            compact_state(pool, INTERACTION_OWNER).await?,
            interaction_before
        );
        assert_eq!(compact_state(pool, MESSAGE_OWNER).await?, message_before);

        let canonical = HookExternalSession {
            external_id: CANONICAL_EXTERNAL,
            source: "claude",
            project_id: Some(PROJECT),
            session_type: Some("terminal"),
        };
        assert_eq!(
            rows.cached_session_row(canonical).await?.map(|row| row.id),
            Some(CANONICAL)
        );
        assert!(
            rows.cached_session_row(HookExternalSession {
                external_id: OBSERVED_EXTERNAL,
                ..canonical
            })
            .await?
            .is_none()
        );
        let repeated = prepare(&rows, pool, CANONICAL_EXTERNAL).await;
        assert_eq!(repeated.metadata["_platform_session_id"], json!(CANONICAL));
        assert!(!repeated.metadata.contains_key("_observed_external_id"));
        Ok(())
    })
}

#[test]
fn compact_recovery_refuses_a_live_foreign_project_without_mutating_either_row()
-> anyhow::Result<()> {
    with_compact_hub(async |pool| {
        seed_compact(pool, FOREIGN, AWAY, "active", None).await?;
        let canonical_before = compact_state(pool, CANONICAL).await?;
        let status: StatusSink = Arc::new(|_| {});
        let rows = HookRows::new(pool, &status, None, MACHINE);
        for source in ["claude", "codex"] {
            pool.get()
                .await?
                .execute(
                    "UPDATE sessions SET source = $1 WHERE id = $2",
                    &[&source, &FOREIGN],
                )
                .await?;
            let foreign_before = compact_state(pool, FOREIGN).await?;
            let result = prepare(&rows, pool, OBSERVED_EXTERNAL).await;

            assert_eq!(
                result.metadata["_session_resolution_error"]["error_code"],
                json!("compact_identity_conflict"),
                "foreign source {source}"
            );
            assert_eq!(
                result.metadata["_session_resolution_error"]["conflicting_session_ids"],
                json!([])
            );
            assert_eq!(result.session_id, OBSERVED_EXTERNAL);
            assert!(!result.metadata.contains_key("_platform_session_id"));
            assert!(!result.metadata.contains_key("_observed_external_id"));
            assert_eq!(compact_state(pool, CANONICAL).await?, canonical_before);
            assert_eq!(compact_state(pool, FOREIGN).await?, foreign_before);
        }
        Ok(())
    })
}
