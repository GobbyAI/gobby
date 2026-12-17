use std::time::Duration;

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::PoolSettings;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use serde_json::{Value, json};

use super::*;
use crate::sessions::verified_identity::Witness;

const HUB: &str = "7c611000-0000-4000-8000-000000000002";
const OTHER_MACHINE: &str = "7c611000-0000-4000-8000-000000000003";
const THREAD: &str = "cli-claim-thread";
const PID: u32 = 4242;
const STARTED: f64 = 1_700_000_000.25;

fn database() -> anyhow::Result<RunDatabase> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    anyhow::ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    let mut client = connect_readwrite_without_grant(database.url())?;
    client.batch_execute(
        "INSERT INTO users (id, email, name, password_hash) VALUES
            ('7c611000-0000-4000-8000-000000000001', 'cli-claim@example.invalid', 'Fixture', 'unused');
         INSERT INTO machines (id, owner_user_id) VALUES
            ('7c611000-0000-4000-8000-000000000002', '7c611000-0000-4000-8000-000000000001'),
            ('7c611000-0000-4000-8000-000000000003', '7c611000-0000-4000-8000-000000000001');",
    )?;
    Ok(database)
}

/// Run `body` against a pool on a freshly migrated run database.
fn with_pool(body: impl AsyncFnOnce(&Pool) -> anyhow::Result<()>) -> anyhow::Result<()> {
    let database = database()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-ingress-cli-claim-witness-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            body(&pool).await
        })
}

/// A terminal row to seed, in a project of its own so same-thread rows fit
/// `idx_sessions_unique`.
struct Seed<'a> {
    machine: &'a str,
    source: &'a str,
    external_id: &'a str,
    status: &'a str,
    age_secs: f64,
    terminal_context: Value,
}

impl Seed<'_> {
    /// A live terminal row for the thread on the hub, owned by `pid` started at `started`.
    fn owned(pid: u32, started: Value) -> Self {
        Seed {
            machine: HUB,
            source: "claude",
            external_id: THREAD,
            status: "active",
            age_secs: 0.0,
            terminal_context: json!({"parent_pid": pid, "parent_create_time": started}),
        }
    }

    /// Insert the row; return its session and project ids.
    async fn insert(&self, pool: &Pool) -> anyhow::Result<(Uuid, Uuid)> {
        let client = pool.get().await?;
        let project: Uuid = client
            .query_one(
                "INSERT INTO projects (id, name)
                 SELECT id, 'cli-claim-' || id::text FROM (SELECT gen_random_uuid() AS id) AS fresh
                 RETURNING id",
                &[],
            )
            .await?
            .get(0);
        let session: Uuid = client
            .query_one(
                "INSERT INTO sessions
                    (id, external_id, machine_id, project_id, source, status, seq_num,
                     terminal_context, created_at)
                 VALUES (gen_random_uuid(), $1, $2::text::uuid, $3, $4, $5, 1,
                         $6::text::jsonb, now() - make_interval(secs => $7::float8))
                 RETURNING id",
                &[
                    &self.external_id,
                    &self.machine,
                    &project,
                    &self.source,
                    &self.status,
                    &self.terminal_context.to_string(),
                    &self.age_secs,
                ],
            )
            .await?
            .get(0);
        Ok((session, project))
    }
}

fn proof(pid: u32, started: f64) -> ProvenCli {
    ProvenCli::for_test(pid, started, None)
}

async fn verify(pool: &Pool, proof: ProvenCli) -> anyhow::Result<Option<VerifiedSession>> {
    VerifiedSession::from_cli_claim(
        pool,
        Uuid::parse_str(HUB)?,
        SessionSource::Claude,
        THREAD,
        proof,
    )
    .await
}

#[test]
fn the_owning_cli_verifies_the_newest_live_row() -> anyhow::Result<()> {
    with_pool(async |pool| {
        let (session, project) = Seed::owned(PID, json!(STARTED)).insert(pool).await?;
        let verified = verify(pool, proof(PID, STARTED))
            .await?
            .expect("the owning CLI verifies its row");
        assert_eq!(verified.session_id(), session);
        assert_eq!(verified.project_id(), project);
        assert_eq!(verified.hub_machine(), Uuid::parse_str(HUB)?);
        assert_eq!(verified.source(), SessionSource::Claude);
        assert_eq!(verified.external_id(), THREAD);
        assert_eq!(verified.witness(), Witness::CliClaim);
        Ok(())
    })
}

#[test]
fn a_start_within_a_second_of_the_stored_one_verifies() -> anyhow::Result<()> {
    with_pool(async |pool| {
        let (session, _) = Seed::owned(PID, json!(STARTED)).insert(pool).await?;
        let verified = verify(pool, proof(PID, STARTED + 0.5)).await?;
        assert_eq!(verified.map(|v| v.session_id()), Some(session));
        Ok(())
    })
}

#[test]
fn a_start_a_second_or_more_away_does_not_verify() -> anyhow::Result<()> {
    with_pool(async |pool| {
        Seed::owned(PID, json!(STARTED)).insert(pool).await?;
        assert!(verify(pool, proof(PID, STARTED + 1.0)).await?.is_none());
        assert!(verify(pool, proof(PID, STARTED - 1.0)).await?.is_none());
        Ok(())
    })
}

#[test]
fn another_pid_does_not_verify() -> anyhow::Result<()> {
    with_pool(async |pool| {
        Seed::owned(PID, json!(STARTED)).insert(pool).await?;
        assert!(verify(pool, proof(PID + 1, STARTED)).await?.is_none());
        Ok(())
    })
}

#[test]
fn a_stored_start_that_is_not_a_number_does_not_verify() -> anyhow::Result<()> {
    with_pool(async |pool| {
        Seed::owned(PID, json!(STARTED.to_string()))
            .insert(pool)
            .await?;
        assert!(verify(pool, proof(PID, STARTED)).await?.is_none());
        Ok(())
    })
}

#[test]
fn a_row_without_a_stored_start_does_not_verify() -> anyhow::Result<()> {
    with_pool(async |pool| {
        Seed {
            terminal_context: json!({"parent_pid": PID}),
            ..Seed::owned(PID, Value::Null)
        }
        .insert(pool)
        .await?;
        assert!(verify(pool, proof(PID, STARTED)).await?.is_none());
        Ok(())
    })
}

#[test]
fn no_row_for_this_hub_source_and_thread_does_not_verify() -> anyhow::Result<()> {
    with_pool(async |pool| {
        assert!(verify(pool, proof(PID, STARTED)).await?.is_none());
        for seed in [
            Seed {
                machine: OTHER_MACHINE,
                ..Seed::owned(PID, json!(STARTED))
            },
            Seed {
                source: "codex",
                ..Seed::owned(PID, json!(STARTED))
            },
            Seed {
                external_id: "another-thread",
                ..Seed::owned(PID, json!(STARTED))
            },
        ] {
            seed.insert(pool).await?;
        }
        assert!(verify(pool, proof(PID, STARTED)).await?.is_none());
        Ok(())
    })
}

#[test]
fn a_row_that_is_no_longer_live_does_not_verify() -> anyhow::Result<()> {
    with_pool(async |pool| {
        Seed {
            status: "expired",
            ..Seed::owned(PID, json!(STARTED))
        }
        .insert(pool)
        .await?;
        assert!(verify(pool, proof(PID, STARTED)).await?.is_none());
        Ok(())
    })
}

#[test]
fn the_newest_live_row_decides() -> anyhow::Result<()> {
    with_pool(async |pool| {
        Seed {
            age_secs: 60.0,
            ..Seed::owned(PID, json!(STARTED))
        }
        .insert(pool)
        .await?;
        let (newer, _) = Seed::owned(PID + 1, json!(STARTED)).insert(pool).await?;
        assert!(verify(pool, proof(PID, STARTED)).await?.is_none());
        let verified = verify(pool, proof(PID + 1, STARTED)).await?;
        assert_eq!(verified.map(|v| v.session_id()), Some(newer));
        Ok(())
    })
}

#[test]
fn a_newer_live_row_after_the_read_refuses_the_older_one() -> anyhow::Result<()> {
    with_pool(async |pool| {
        let (session, project) = Seed {
            age_secs: 60.0,
            ..Seed::owned(PID, json!(STARTED))
        }
        .insert(pool)
        .await?;
        let read = VerifiedSession {
            hub_machine: Uuid::parse_str(HUB)?,
            session_id: session,
            project_id: project,
            source: SessionSource::Claude,
            external_id: THREAD.to_owned(),
            witness: Witness::CliClaim,
        };
        let (newer, confirmed) = pool
            .transaction(None, async |txn: &Transaction<'_>| {
                let (newer, _) = Seed::owned(PID, json!(STARTED)).insert(pool).await?;
                anyhow::Ok((newer, confirm(txn, &read, proof(PID, STARTED)).await?))
            })
            .await?;
        assert!(
            !confirmed,
            "a newer live row refuses the row read before it"
        );
        let verified = verify(pool, proof(PID, STARTED)).await?;
        assert_eq!(verified.map(|v| v.session_id()), Some(newer));
        Ok(())
    })
}
