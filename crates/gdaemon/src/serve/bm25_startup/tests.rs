use gobby_core::bootstrap::parse_hub_database_bootstrap;
use gobby_core::family::{ConfigEpoch, ContextParts, config_channel};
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

#[test]
fn only_native_hub_binds_startup_and_verification() -> anyhow::Result<()> {
    let mut bootstrap = parse_hub_database_bootstrap("hub: true")?.expect("hub bootstrap");
    for (mode, route, expected) in [
        (RunMode::Hub, None, false),
        (RunMode::Hub, Some(RouteBackend::Proxy), false),
        (RunMode::Standalone, Some(RouteBackend::Native), false),
        (RunMode::Node, Some(RouteBackend::Native), false),
        (RunMode::Hub, Some(RouteBackend::Native), true),
    ] {
        bootstrap.mode = mode;
        bootstrap.front_door.routes.clear();
        if let Some(route) = route {
            bootstrap.front_door.routes.insert(FAMILY.to_owned(), route);
        }
        let mut extensions = Extensions::new();
        install(&mut extensions, &bootstrap);
        assert_eq!(extensions.get::<StartupRepair>().is_some(), expected);
        assert_eq!(
            extensions.get::<Arc<dyn CodeIndexVerification>>().is_some(),
            expected
        );
    }
    Ok(())
}

fn native_context() -> anyhow::Result<FamilyContext> {
    let mut bootstrap = parse_hub_database_bootstrap("hub: true")?.expect("hub bootstrap");
    bootstrap
        .front_door
        .routes
        .insert(FAMILY.to_owned(), RouteBackend::Native);
    let mut extensions = Extensions::new();
    install(&mut extensions, &bootstrap);
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    Ok(FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: None,
        config,
        home: Default::default(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    }))
}

#[tokio::test]
async fn disabled_index_or_missing_authority_stays_dormant() -> anyhow::Result<()> {
    let context = native_context()?;
    let fence = WriteFence::new(DEPLOYMENT, 1);
    assert!(start(&context, None, Some(&fence)).is_none());
    assert!(start(&context, Some("unused"), None).is_none());
    let active_values = serde_json::from_value(json!({"code_index.enabled": false}))?;
    context
        .config_publisher()
        .reload(|| async {
            Ok::<_, anyhow::Error>(ConfigEpoch {
                revision: 1,
                active_values: Arc::new(active_values),
            })
        })
        .await?;
    assert!(start(&context, Some("unused"), Some(&fence)).is_none());
    assert!(!context.degraded().contains(SERVICE));
    Ok(())
}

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

fn wait_for_disconnect(client: &mut postgres::Client) -> anyhow::Result<()> {
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while connected(client)? {
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "stopped repair kept its connection"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

// The synchronous PostgreSQL client probes outside the runtime. Drive the spawned
// repair between probes, and proceed only when the database confirms the state.
fn wait_for_repair(
    runtime: &tokio::runtime::Runtime,
    mut ready: impl FnMut() -> anyhow::Result<bool>,
) -> anyhow::Result<()> {
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut poll = runtime.block_on(async { tokio::time::interval(Duration::from_millis(20)) });
    while !ready()? {
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "repair did not reach the expected state"
        );
        runtime.block_on(poll.tick());
    }
    Ok(())
}

fn cancel_at_write_fence(
    runtime: &tokio::runtime::Runtime,
    context: &FamilyContext,
    client: &mut postgres::Client,
    url: &str,
) -> anyhow::Result<()> {
    let fence = WriteFence::new(DEPLOYMENT, 1);
    let mut transaction = client.transaction()?;
    transaction.execute("SELECT pg_advisory_xact_lock($1)", &[&fence.key()])?;
    let pending = {
        let _guard = runtime.enter();
        start(context, Some(url), Some(&fence)).expect("native hub repair")
    };
    wait_for_repair(runtime, || {
        // The transaction holds the fence across polls. Refresh its activity snapshot.
        transaction.execute("SELECT pg_stat_clear_snapshot()", &[])?;
        let waiting: bool = transaction
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                                WHERE datname = current_database() AND application_name = $1
                                  AND wait_event_type = 'Lock' AND wait_event = 'advisory')",
                &[&APPLICATION],
            )?
            .try_get(0)?;
        Ok(waiting)
    })?;
    pending.abort();
    assert!(
        runtime
            .block_on(pending)
            .expect_err("stop aborts publication")
            .is_cancelled()
    );
    transaction.rollback()?;
    wait_for_disconnect(client)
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
    let context = native_context()?;
    let active_values =
        serde_json::from_value(json!({"code_index.maintenance_index_timeout_seconds": 1.375}))?;
    runtime.block_on(context.config_publisher().reload(|| async {
        Ok::<_, anyhow::Error>(ConfigEpoch {
            revision: 1,
            active_values: Arc::new(active_values),
        })
    }))?;
    let repair = context
        .extension::<Arc<dyn CodeIndexVerification>>()
        .expect("bound verification");
    let run = |epoch| {
        runtime.block_on(async {
            start(
                &context,
                Some(db.url()),
                Some(&WriteFence::new(DEPLOYMENT, epoch)),
            )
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

    cancel_at_write_fence(&runtime, &context, &mut client, db.url())?;
    assert_eq!(
        filenodes(&mut client)?,
        before,
        "a cancelled repair cannot reindex after the fence opens"
    );
    assert!(repair.verification().is_none());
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
    let pending = {
        let _guard = runtime.enter();
        context
            .extension::<StartupRepair>()
            .expect("bound repair")
            .launch(
                &context,
                db.url().to_owned(),
                Duration::from_secs(30),
                WriteFence::new(DEPLOYMENT, 1),
            )
    };
    wait_for_repair(&runtime, || connected(&mut client))?;
    pending.abort();
    assert!(
        runtime
            .block_on(pending)
            .expect_err("stop aborts publication")
            .is_cancelled()
    );
    drop(runtime);
    wait_for_disconnect(&mut client)?;
    assert_eq!(
        filenodes(&mut client)?,
        after,
        "stopped repair does not change the indexes"
    );
    Ok(())
}

/// A loopback server that refuses every startup with PostgreSQL detail and hint text.
fn refusing_server(marker: &str) -> anyhow::Result<std::net::SocketAddr> {
    use std::io::{Read, Write};

    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let address = listener.local_addr()?;
    let fields = format!("SFATAL\0C53300\0M{marker}\0D{marker}\0H{marker}\0\0");
    let mut reply = vec![b'E'];
    reply.extend(u32::try_from(fields.len() + 4)?.to_be_bytes());
    reply.extend(fields.as_bytes());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let _ = stream.read(&mut [0; 1024]);
            let _ = stream.write_all(&reply);
        }
    });
    Ok(address)
}

#[tokio::test]
async fn a_failed_repair_logs_index_states_without_database_text() -> anyhow::Result<()> {
    const MARKER: &str = "synthetic-private-database-text";
    let address = refusing_server(MARKER)?;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("bm25.log");
    let _capture = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(Mutex::new(std::fs::File::create_new(&path)?))
            .finish(),
    );
    let context = FamilyContext::unconfigured();

    Arc::new(StartupRepair::default())
        .launch(
            &context,
            format!("postgresql://fixture@{address}/fixture?sslmode=disable"),
            Duration::from_secs(1),
            WriteFence::new(DEPLOYMENT, 1),
        )
        .await?;

    let log = std::fs::read_to_string(&path)?;
    assert!(log.contains("Code-index BM25 recovery failed"), "{log}");
    assert!(log.contains("code_symbols_search_bm25: error"), "{log}");
    assert!(!log.contains(MARKER), "{log}");
    assert!(context.degraded().contains(SERVICE));
    Ok(())
}
