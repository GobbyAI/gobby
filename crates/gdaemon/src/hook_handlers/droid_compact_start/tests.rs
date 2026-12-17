use std::{sync::Arc, time::Duration};

use gobby_core::{
    postgres::connect_readwrite_without_grant,
    postgres_pool::PoolSettings,
    schema::{SchemaRunner, schema_identity},
};
use gobby_sessions::{hook_rows::HookExternalSession, mutate::StatusSink};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{GuardMode, check_test_hub, database_url_for_tests},
};
use gobby_workflows::event::SessionSource;
use serde_json::{Value, json};

use super::*;
use crate::hook_handlers::test_support::event;

const USER: Uuid = Uuid::from_u128(610);
const MACHINE: Uuid = Uuid::from_u128(611);
const PROJECT: Uuid = Uuid::from_u128(612);
const SESSION: Uuid = Uuid::from_u128(613);
const OTHER_MACHINE: Uuid = Uuid::from_u128(614);
const OTHER_PROJECT: Uuid = Uuid::from_u128(615);
const OTHER_SESSION: Uuid = Uuid::from_u128(616);
const PREVIOUS: &str = "droid-predecessor-fixture";
const OBSERVED: &str = "droid-successor-fixture";
const OLD_PATH: &str = "/fixture/droid/old.jsonl";
const NEW_PATH: &str = "/fixture/droid/new.jsonl";
const SCOPE: HookMutationScope = HookMutationScope {
    machine_id: MACHINE,
    project_id: PROJECT,
};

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

async fn seed(pool: &Pool) -> anyhow::Result<()> {
    let client = pool.get().await?;
    client
        .execute(
            "INSERT INTO users (id, email, name, password_hash)
         VALUES ($1, 'droid-compact@example.invalid', 'Fixture', 'unused')",
            &[&USER],
        )
        .await?;
    client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $3), ($2, $3)",
            &[&MACHINE, &OTHER_MACHINE, &USER],
        )
        .await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'fixture'), ($2, 'fixture-other')",
            &[&PROJECT, &OTHER_PROJECT],
        )
        .await?;
    client
        .execute(
            "INSERT INTO sessions (
             id, external_id, machine_id, project_id, source, session_type,
             status, transcript_path, transcript_processed, last_activity, updated_at
         ) VALUES ($1, $2, $3, $4, 'droid', 'terminal', 'awaiting_handoff', $5, TRUE,
                   TIMESTAMPTZ '2026-01-01 00:00:00+00', TIMESTAMPTZ '2026-01-01 00:00:00+00')",
            &[&SESSION, &PREVIOUS, &MACHINE, &PROJECT, &OLD_PATH],
        )
        .await?;
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
            &[
                &SESSION,
                &json!({"handoff_source": "compact", "fixture_other": "keep"}),
            ],
        )
        .await?;
    Ok(())
}

fn with_fixture(
    test: impl for<'a> AsyncFnOnce(Fixture<'a>) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let database = database()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-droid-compact-start-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            seed(&pool).await?;
            let sink: StatusSink = Arc::new(|_| {});
            let rows = HookRows::new(&pool, &sink, None, MACHINE);
            anyhow::ensure!(
                rows.lookup_session_id(identity(PREVIOUS)).await? == Some(SESSION),
                "seed the previous provider ID in the hook cache"
            );
            test(Fixture { pool: &pool, rows }).await
        })
}

struct Fixture<'a> {
    pool: &'a Pool,
    rows: HookRows<'a>,
}

#[derive(Debug, PartialEq)]
struct Snapshot {
    external_id: String,
    status: Option<String>,
    transcript_path: Option<String>,
    transcript_processed: Option<bool>,
    last_activity: Option<String>,
    updated_at: Option<String>,
    variables: Value,
}

fn identity(external_id: &str) -> HookExternalSession<'_> {
    HookExternalSession {
        external_id,
        source: "droid",
        project_id: Some(PROJECT),
        session_type: Some("terminal"),
    }
}

impl Fixture<'_> {
    async fn snapshot(&self) -> anyhow::Result<Snapshot> {
        let client = self.pool.get().await?;
        let row = client
            .query_one(
                "SELECT s.external_id, s.status, s.transcript_path, s.transcript_processed,
                    s.last_activity::text, s.updated_at::text, v.variables
             FROM sessions s JOIN session_variables v ON v.session_id = s.id
             WHERE s.id = $1",
                &[&SESSION],
            )
            .await?;
        Ok(Snapshot {
            external_id: row.get(0),
            status: row.get(1),
            transcript_path: row.get(2),
            transcript_processed: row.get(3),
            last_activity: row.get(4),
            updated_at: row.get(5),
            variables: row.get(6),
        })
    }

    async fn lookup(&self, external_id: &str) -> anyhow::Result<Option<Uuid>> {
        Ok(self.rows.get_session_id(identity(external_id)).await?)
    }

    async fn delivery(
        &self,
        event: &HookEvent,
        input: DroidCompactStart<'_>,
    ) -> Result<bool, HandlerError> {
        droid_compact_start(event, input, self.pool, &self.rows).await
    }
}

fn delivery() -> HookEvent {
    let mut delivery = event(HookEventType::SessionStart);
    delivery.source = SessionSource::Droid;
    delivery.session_id = OBSERVED.into();
    delivery.data.insert("source".into(), json!("compact"));
    delivery
        .data
        .insert("previous_session_id".into(), json!(PREVIOUS));
    delivery
        .data
        .insert("transcript_path".into(), json!("/fixture/unaccepted.jsonl"));
    delivery
        .metadata
        .insert("_platform_session_id".into(), json!(SESSION));
    delivery
}

fn admitted() -> DroidCompactStart<'static> {
    DroidCompactStart {
        scope: SCOPE,
        witness: Some(DroidCompactWitness {
            session_id: SESSION,
            previous_external_id: PREVIOUS,
        }),
        accepted_transcript_path: Some(NEW_PATH),
    }
}

#[test]
fn verified_rotation_settles_status_marker_transcript_and_mappings() -> anyhow::Result<()> {
    with_fixture(async |fixture| {
        let before = fixture.snapshot().await?;
        assert_eq!(fixture.lookup(PREVIOUS).await?, Some(SESSION));
        assert_eq!(fixture.lookup(OBSERVED).await?, None);

        assert_eq!(fixture.delivery(&delivery(), admitted()).await, Ok(true));

        let after = fixture.snapshot().await?;
        assert_eq!(after.external_id, OBSERVED);
        assert_eq!(after.status.as_deref(), Some("active"));
        assert_eq!(after.transcript_path.as_deref(), Some(NEW_PATH));
        assert_eq!(after.transcript_processed, Some(false));
        assert_ne!(after.last_activity, before.last_activity);
        assert_ne!(after.updated_at, before.updated_at);
        assert_eq!(after.variables, json!({"fixture_other": "keep"}));
        assert_eq!(fixture.lookup(PREVIOUS).await?, None);
        assert_eq!(fixture.lookup(OBSERVED).await?, Some(SESSION));
        Ok(())
    })
}

#[test]
fn previous_id_mismatch_preserves_status_transcript_and_cache() -> anyhow::Result<()> {
    with_fixture(async |fixture| {
        let before = fixture.snapshot().await?;
        assert_eq!(fixture.lookup(PREVIOUS).await?, Some(SESSION));
        let mut input = admitted();
        input.witness = Some(DroidCompactWitness {
            session_id: SESSION,
            previous_external_id: "wrong-predecessor",
        });
        assert_eq!(fixture.delivery(&delivery(), input).await, Ok(false));
        assert_eq!(fixture.snapshot().await?, before);
        assert_eq!(fixture.lookup(PREVIOUS).await?, Some(SESSION));
        assert_eq!(fixture.lookup(OBSERVED).await?, None);
        Ok(())
    })
}

#[test]
fn wrong_machine_or_project_cannot_rotate_the_row() -> anyhow::Result<()> {
    with_fixture(async |fixture| {
        let before = fixture.snapshot().await?;
        for scope in [
            HookMutationScope {
                machine_id: OTHER_MACHINE,
                project_id: PROJECT,
            },
            HookMutationScope {
                machine_id: MACHINE,
                project_id: OTHER_PROJECT,
            },
        ] {
            let mut input = admitted();
            input.scope = scope;
            assert_eq!(fixture.delivery(&delivery(), input).await, Ok(false));
            assert_eq!(fixture.snapshot().await?, before);
        }
        Ok(())
    })
}

#[test]
fn candidate_from_reported_ids_has_no_write_authority() -> anyhow::Result<()> {
    with_fixture(async |fixture| {
        let before = fixture.snapshot().await?;
        let mut input = admitted();
        input.witness = None;
        assert_eq!(fixture.delivery(&delivery(), input).await, Ok(false));
        assert_eq!(fixture.snapshot().await?, before);
        assert_eq!(fixture.lookup(OBSERVED).await?, None);
        Ok(())
    })
}

#[test]
fn conflicting_observed_id_preserves_both_rows() -> anyhow::Result<()> {
    with_fixture(async |fixture| {
        let client = fixture.pool.get().await?;
        client.execute(
            "INSERT INTO sessions (id, external_id, machine_id, project_id, source, session_type, status)
             VALUES ($1, $2, $3, $4, 'droid', 'terminal', 'active')",
            &[&OTHER_SESSION, &OBSERVED, &MACHINE, &PROJECT],
        ).await?;
        drop(client);
        let before = fixture.snapshot().await?;
        assert_eq!(
            fixture.rows.lookup_session_id(identity(OBSERVED)).await?,
            Some(OTHER_SESSION)
        );
        assert!(matches!(
            fixture.delivery(&delivery(), admitted()).await,
            Ok(false) | Err(HandlerError::Handler { .. })
        ));
        assert_eq!(fixture.snapshot().await?, before);
        assert_eq!(fixture.lookup(OBSERVED).await?, Some(OTHER_SESSION));
        Ok(())
    })
}

#[test]
fn verified_retry_settles_a_row_already_on_the_observed_id() -> anyhow::Result<()> {
    with_fixture(async |fixture| {
        let client = fixture.pool.get().await?;
        client
            .execute(
                "UPDATE sessions SET external_id = $2 WHERE id = $1",
                &[&SESSION, &OBSERVED],
            )
            .await?;
        drop(client);

        assert_eq!(fixture.delivery(&delivery(), admitted()).await, Ok(true));
        let after = fixture.snapshot().await?;
        assert_eq!(after.external_id, OBSERVED);
        assert_eq!(after.status.as_deref(), Some("active"));
        assert_eq!(after.transcript_path.as_deref(), Some(NEW_PATH));
        assert_eq!(after.variables, json!({"fixture_other": "keep"}));
        assert_eq!(fixture.lookup(OBSERVED).await?, Some(SESSION));
        Ok(())
    })
}

#[test]
fn missing_accepted_transcript_leaves_the_persisted_path() -> anyhow::Result<()> {
    with_fixture(async |fixture| {
        let mut input = admitted();
        input.accepted_transcript_path = None;

        assert_eq!(fixture.delivery(&delivery(), input).await, Ok(true));
        let after = fixture.snapshot().await?;
        assert_eq!(after.external_id, OBSERVED);
        assert_eq!(after.transcript_path.as_deref(), Some(OLD_PATH));
        assert_eq!(after.transcript_processed, Some(false));
        Ok(())
    })
}

#[test]
fn transcript_failure_rolls_back_rotation_and_leaves_the_cache_unchanged() -> anyhow::Result<()> {
    with_fixture(async |fixture| {
        let client = fixture.pool.get().await?;
        client
            .batch_execute(
                "RESET ROLE;
                 ALTER TABLE sessions ADD CONSTRAINT droid_compact_fixture_reject_transcript
                 CHECK (transcript_path IS DISTINCT FROM '/fixture/droid/new.jsonl');
                 SET ROLE gobby_daemon_runtime;",
            )
            .await?;
        drop(client);
        let before = fixture.snapshot().await?;
        assert_eq!(fixture.lookup(PREVIOUS).await?, Some(SESSION));
        assert_eq!(fixture.lookup(OBSERVED).await?, None);

        assert!(matches!(
            fixture.delivery(&delivery(), admitted()).await,
            Err(HandlerError::Handler { .. })
        ));
        assert_eq!(fixture.snapshot().await?, before);
        assert_eq!(fixture.lookup(PREVIOUS).await?, Some(SESSION));
        assert_eq!(fixture.lookup(OBSERVED).await?, None);
        Ok(())
    })
}
