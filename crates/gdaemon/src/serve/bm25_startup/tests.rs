use gobby_core::family::ConfigEpoch;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};

use super::*;

const DEPLOYMENT: &str = "bm25-startup-test";
const APPLICATION: &str = "gobby-hub-bm25-startup-test-bm25-repair";
const REPAIRED: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/v3/seeds/code_index_bm25_startup_repaired.sql"
));
const DEGRADED: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/v3/seeds/code_index_bm25_startup_degraded.sql"
));

fn filenodes(client: &mut postgres::Client) -> anyhow::Result<[u32; 2]> {
    let row = client.query_one(
        "SELECT pg_relation_filenode('code_symbols_search_bm25'::regclass),
                pg_relation_filenode('code_content_search_bm25'::regclass)",
        &[],
    )?;
    Ok([row.try_get(0)?, row.try_get(1)?])
}

fn connected(client: &mut postgres::Client) -> anyhow::Result<bool> {
    let row = client.query_one(
        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                        WHERE datname = current_database() AND application_name = $1)",
        &[&APPLICATION],
    )?;
    Ok(row.try_get(0)?)
}

#[test]
fn hub_repair_uses_admitted_fence_identity_and_timeout() -> anyhow::Result<()> {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let identity = schema_identity();
    let db = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    let mut client = connect_readwrite_without_grant(db.url())?;
    client.execute(
        "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ($1, 1, 'fixture')",
        &[&DEPLOYMENT],
    )?;
    let verifier = REPAIRED.replace(
        "AS $body$\n        BEGIN",
        "AS $body$\n        BEGIN
            IF current_setting('application_name') <> 'gobby-hub-bm25-startup-test-bm25-repair'
                OR current_setting('statement_timeout') <> '1375ms' THEN
                RAISE EXCEPTION 'BM25 startup verifier received an unexpected connection';
            END IF;",
    );
    assert_ne!(
        verifier, REPAIRED,
        "insert the connection check into the verifier"
    );
    client.batch_execute(&verifier)?;
    let before = filenodes(&mut client)?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let _log_capture =
        tracing::subscriber::set_default(tracing_subscriber::fmt().with_test_writer().finish());
    let context = FamilyContext::unconfigured();
    let active_values =
        serde_json::from_value(json!({"code_index.maintenance_index_timeout_seconds": 1.375}))?;
    runtime.block_on(context.config_publisher().reload(|| async {
        Ok::<_, anyhow::Error>(ConfigEpoch {
            revision: 1,
            active_values: Arc::new(active_values),
        })
    }))?;
    let repair = Arc::new(StartupRepair::default());
    let run = |epoch| {
        runtime.block_on(async {
            repair
                .clone()
                .start(&context, db.url(), &WriteFence::new(DEPLOYMENT, epoch))
                .expect("native hub repair")
                .await
        })
    };
    run(2)?;
    assert_eq!(
        filenodes(&mut client)?,
        before,
        "stale lease leaves the damaged indexes alone"
    );
    assert!(
        repair.verification().is_none(),
        "stale lease publishes no verification"
    );

    run(1)?;
    let after = filenodes(&mut client)?;
    assert_ne!(before[0], after[0]);
    assert_ne!(before[1], after[1]);
    assert_eq!(
        repair.verification().expect("repaired verification")["healthy"],
        true
    );
    assert!(!context.degraded().contains(SERVICE));

    client.batch_execute(DEGRADED)?;
    run(1)?;
    assert_eq!(
        filenodes(&mut client)?,
        after,
        "a verifier error does not trigger REINDEX"
    );
    assert_eq!(
        repair.verification().expect("degraded verification")["healthy"],
        false
    );
    assert!(context.degraded().contains(SERVICE));

    // Hold the same database-wide advisory lock a successor's repair must acquire.
    client.execute(
        "SELECT pg_advisory_lock(hashtextextended('gobby:code-index-bm25-repair', 0))",
        &[],
    )?;
    let pending = runtime.block_on(async {
        repair.clone().launch(
            &context,
            db.url().to_owned(),
            Duration::from_secs(30),
            WriteFence::new(DEPLOYMENT, 1),
        )
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !connected(&mut client)? {
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "repair never connected"
        );
        runtime.block_on(async { tokio::time::sleep(Duration::from_millis(20)).await });
    }
    pending.abort();
    assert!(
        runtime
            .block_on(pending)
            .expect_err("stop aborts publication")
            .is_cancelled()
    );
    drop(runtime);
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while connected(&mut client)? {
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "stopped repair kept waiting for the lock"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        filenodes(&mut client)?,
        after,
        "stopped repair does not change the indexes"
    );
    Ok(())
}
