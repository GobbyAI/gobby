use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, ensure};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::SchemaRunner;
use gobby_daemon::admin_lifecycle::blockers::PgBlockerCounts;
use gobby_daemon::admin_lifecycle::ports::{BlockerCounts, Blockers, PortUnavailable};
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use uuid::Uuid;

const MACHINE: Uuid = Uuid::from_u128(1);
const OTHER_MACHINE: Uuid = Uuid::from_u128(2);
const OWNER: Uuid = Uuid::from_u128(3);
const PROJECT: Uuid = Uuid::from_u128(4);

async fn fixture(seed: fn(&mut postgres::Client) -> Result<()>) -> Result<Option<RunDatabase>> {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        std::env::var("GOBBY_TEST_PROTECT").as_deref() == Ok("1"),
        "blocker tests require the protected test hub"
    );
    tokio::task::spawn_blocking(move || {
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
        let run = start_run_database(&guard)?;
        let mut client = connect_readwrite_without_grant(run.url())?;
        SchemaRunner::new(&mut client, "public")?
            .with_catalog_lock_wait(
                SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            )
            .apply()?;
        client.execute(
            "INSERT INTO users (id, email, name, password_hash) \
             VALUES ($1, 'blockers@example.test', 'Fixture', 'fixture')",
            &[&OWNER],
        )?;
        for machine in [MACHINE, OTHER_MACHINE] {
            client.execute(
                "INSERT INTO machines (id, hostname, os, owner_user_id) \
                 VALUES ($1, $2, 'Fixture', $3)",
                &[&machine, &machine.to_string(), &OWNER],
            )?;
        }
        client.execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'Blocker fixture')",
            &[&PROJECT],
        )?;
        seed(&mut client)?;
        Ok(Some(run))
    })
    .await?
}

async fn counts(run: &RunDatabase) -> Result<Result<Blockers, PortUnavailable>> {
    let pool = Pool::build(
        run.url(),
        PoolSettings {
            max_size: 4,
            application_name: "gobby-gdaemon-blocker-fixture".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?;
    Ok(PgBlockerCounts::new(Arc::new(pool))
        .counts(&MACHINE.to_string())
        .await)
}

fn seed_agent_runs(client: &mut postgres::Client) -> Result<()> {
    for machine in [MACHINE, OTHER_MACHINE] {
        let session = Uuid::new_v4();
        client.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id) \
             VALUES ($1, $2, $3, 'codex', $4)",
            &[&session, &session.to_string(), &machine, &PROJECT],
        )?;
        let cohorts: &[(&str, i32)] = if machine == MACHINE {
            &[
                ("queued", 41),
                ("running", 41),
                ("pending", 41),
                ("completed", 1),
            ]
        } else {
            &[("running", 1)]
        };
        for (status, count) in cohorts {
            client.execute(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, status, prompt) \
                 SELECT gen_random_uuid(), $1, $2, 'codex', $3, 'fixture' \
                   FROM generate_series(1, $4)",
                &[&machine, &session, status, count],
            )?;
        }
    }
    Ok(())
}

fn seed_cron_runs(client: &mut postgres::Client) -> Result<()> {
    let cohorts = [
        (MACHINE, "pending", Some("scheduler-a")),
        (MACHINE, "running", Some("scheduler-b")),
        (MACHINE, "running", None),
        (MACHINE, "completed", Some("scheduler-a")),
        (OTHER_MACHINE, "running", Some("scheduler-a")),
    ];
    for (machine, status, owner) in cohorts {
        let job = Uuid::new_v4();
        client.execute(
            "INSERT INTO cron_jobs (id, project_id, name, schedule_type, interval_seconds, \
                                    action_type, action_config, enabled) \
             VALUES ($1, $2, $3, 'interval', 86400, 'shell', '{}'::jsonb, false)",
            &[&job, &PROJECT, &job.to_string()],
        )?;
        client.execute(
            "INSERT INTO cron_runs (id, cron_job_id, machine_id, status, triggered_at, scheduler_owner) \
             VALUES (gen_random_uuid(), $1, $2, $3, now(), $4)",
            &[&job, &machine, &status, &owner],
        )?;
    }
    Ok(())
}

#[tokio::test]
async fn agent_count_is_a_real_count_above_100() -> Result<()> {
    let Some(run) = fixture(seed_agent_runs).await? else {
        return Ok(());
    };
    assert_eq!(
        counts(&run).await?,
        Ok(Blockers {
            agent_runs: 123,
            cron_runs: 0
        }),
    );
    Ok(())
}

#[tokio::test]
async fn counts_any_cron_owner_on_this_machine() -> Result<()> {
    let Some(run) = fixture(seed_cron_runs).await? else {
        return Ok(());
    };
    assert_eq!(
        counts(&run).await?,
        Ok(Blockers {
            agent_runs: 0,
            cron_runs: 3
        }),
    );
    Ok(())
}
