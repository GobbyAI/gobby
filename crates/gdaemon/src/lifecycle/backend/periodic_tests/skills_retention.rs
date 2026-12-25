use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::Result;
use gobby_core::family::{ConfigEpoch, FamilyContext};
use gobby_core::periodic::{AttemptContext, NativeStop};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::write_fence::WriteFence;
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use serde_json::json;
use tokio::sync::watch;
use tokio_postgres::{Client, NoTls};

use super::construct;
use crate::periodic::natives::NATIVE_STEPS;

const TOKEN: &str = "skills-retention-fixture";
const STEP: &str = "skill-retention-purge";

#[tokio::test]
async fn native_skills_retention_uses_captured_cutoffs_and_purges_one_batch() -> Result<()> {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let run = tokio::task::spawn_blocking(move || -> Result<_> {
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
    })
    .await??;
    let (db, connection) = tokio_postgres::connect(run.url(), NoTls).await?;
    let driver = tokio::spawn(connection);
    let anchor = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
    seed_retention_rows(&db, anchor).await?;

    let home = tempfile::tempdir()?;
    std::fs::write(
        home.path().join("bootstrap.yaml"),
        format!(
            "datastore_mode: local\nhub: true\ndatabase_url: {}\n",
            run.url()
        ),
    )?;
    let fence = WriteFence::new(TOKEN, 1);
    let pool = crate::native_pools::build_serve(run.url())?.with_fence(fence.clone());
    let family = construct::family(home.path(), false, Some(Arc::new(pool)));
    let lease_registry = |fence: &WriteFence, family: &FamilyContext| {
        super::super::daemon_lease(
            home.path(),
            NATIVE_STEPS,
            &BTreeSet::from(["skills"]),
            Some(fence),
            Some(family),
            false,
            None,
        )
        .0
    };
    let successor = WriteFence::new(TOKEN, 2);
    assert!(
        lease_registry(&successor, &family).native(STEP).is_none(),
        "mismatched fence cannot bind"
    );
    let unfenced_pool = Arc::new(crate::native_pools::build_serve(run.url())?);
    let unfenced_family = construct::family(home.path(), false, Some(unfenced_pool));
    assert!(
        lease_registry(&fence, &unfenced_family)
            .native(STEP)
            .is_none(),
        "an unarmed serve pool cannot bind"
    );
    let step = lease_registry(&fence, &family)
        .native(STEP)
        .expect("native retention is bound");
    let (_stop, stop) = watch::channel(false);
    let mut attempt = AttemptContext {
        epoch: ConfigEpoch::unpublished(),
        utc_anchor: anchor,
    };
    let outcome = step
        .run(NativeStop(stop.clone()), Some(&attempt), None)
        .await;
    assert!(outcome.ok, "default retention pass: {outcome:?}");
    assert_eq!(
        skill_names(&db).await?,
        [
            "cutoff-default",
            "cutoff-override",
            "expired-1",
            "in-window",
            "live",
            "middle"
        ],
        "the first pass removes precisely the oldest 500 rows",
    );
    let companions: i64 = db
        .query_one("SELECT count(*) FROM skill_files", &[])
        .await?
        .get(0);
    assert_eq!(companions, 0, "purged Skills cascade their companion rows");
    let history: String = db
        .query_one("SELECT skill_name FROM session_skills", &[])
        .await?
        .get(0);
    assert_eq!(history, "expired-501", "session usage survives the purge");

    attempt.epoch = ConfigEpoch {
        revision: 1,
        active_values: Arc::new(serde_json::Map::from_iter([(
            "skills.soft_delete_retention_days".to_owned(),
            json!(7),
        )])),
    };
    let outcome = step
        .run(NativeStop(stop.clone()), Some(&attempt), None)
        .await;
    assert!(outcome.ok, "configured retention pass: {outcome:?}");
    assert_eq!(
        skill_names(&db).await?,
        ["cutoff-override", "in-window", "live"]
    );

    db.execute(
        "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
        &[&TOKEN],
    )
    .await?;
    attempt.utc_anchor += Duration::from_secs(2 * 86_400);
    let outcome = step.run(NativeStop(stop), Some(&attempt), None).await;
    assert!(
        !outcome.ok,
        "the old lease must fail after the epoch changes"
    );
    assert_eq!(
        skill_names(&db).await?,
        ["cutoff-override", "in-window", "live"]
    );
    drop(db);
    driver.await??;
    Ok(())
}

async fn seed_retention_rows(db: &Client, anchor: SystemTime) -> Result<()> {
    db.execute(
        "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ($1, 1, 'fixture')",
        &[&TOKEN],
    )
    .await?;
    db.execute(
        "INSERT INTO skills (id, name, description, content, deleted_at)
         SELECT gen_random_uuid(), 'expired-' || n, 'fixture', 'fixture',
                $1::timestamptz - (31 * 86400 + n) * interval '1 second'
           FROM generate_series(1, 501) n
         UNION ALL
         SELECT gen_random_uuid(), name, 'fixture', 'fixture',
                $1::timestamptz - days * 86400 * interval '1 second'
           FROM (VALUES ('cutoff-default', 30), ('middle', 14), ('cutoff-override', 7),
                        ('in-window', 6), ('live', NULL)) AS fixture(name, days)",
        &[&anchor],
    )
    .await?;
    db.batch_execute(
        "INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash, deleted_at)
         SELECT gen_random_uuid(), id, 'references/guide.md', 'reference', 'fixture', 'hash',
                deleted_at FROM skills WHERE name = 'expired-501';
         INSERT INTO users (id, email, name, password_hash) VALUES
           ('7e000000-0000-4000-8000-000000000001', 'retention@example.test', 'Retention', 'fixture');
         INSERT INTO machines (id, owner_user_id) VALUES
           ('7e000000-0000-4000-8000-000000000002', '7e000000-0000-4000-8000-000000000001');
         INSERT INTO projects (id, name) VALUES
           ('7e000000-0000-4000-8000-000000000003', 'Retention fixture');
         INSERT INTO sessions (id, external_id, machine_id, source, project_id) VALUES
           ('7e000000-0000-4000-8000-000000000004', 'retention-fixture',
            '7e000000-0000-4000-8000-000000000002', 'codex', '7e000000-0000-4000-8000-000000000003');
         INSERT INTO session_skills (session_id, skill_name) VALUES
           ('7e000000-0000-4000-8000-000000000004', 'expired-501');",
    )
    .await?;
    Ok(())
}

async fn skill_names(db: &Client) -> Result<Vec<String>> {
    Ok(db
        .query("SELECT name FROM skills ORDER BY name", &[])
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect())
}
