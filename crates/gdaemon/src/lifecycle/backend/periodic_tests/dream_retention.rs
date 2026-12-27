use super::*;
use anyhow::{Context, Result};
use axum::{Json, Router, http::StatusCode, routing::post};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::config::FalkorConfig;
use gobby_core::falkor::GraphClient;
use gobby_core::family::ConfigEpoch;
use gobby_core::periodic::AttemptContext;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::write_fence::WriteFence;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::falkor_store::isolated_falkor;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use std::time::SystemTime;
use tokio_postgres::{Client, NoTls};
use tracing::instrument::WithSubscriber;

use crate::front_door::registry::{FAMILIES, activation_plan};
use crate::lifecycle::ownership::{OWNER_TABLE, OwnerKey, OwnerSnapshot};

const GROUP: &str = "session-expire";
const PURGE: &str = "dream-hidden-purge";
const PRUNE: &str = "dream-run-history-prune";
const PROMPTS: &str = "prompt-file-cleanup";
const STEPS: [&str; 2] = [PURGE, PRUNE];
const TOKEN: &str = "dream-retention-fixture";
const LAZY_URL: &str = "postgresql://127.0.0.1:1/dream_retention_fixture";

fn anchor() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000)
}

fn family(home: &Path, url: &str, fence: &WriteFence) -> Result<FamilyContext> {
    let pool = crate::native_pools::build_serve(url)?.with_fence(fence.clone());
    Ok(construct::family(home, false, Some(Arc::new(pool))))
}

fn registry(
    family: &FamilyContext,
    url: &str,
    fence: &WriteFence,
    hub: bool,
    backend: Option<RouteBackend>,
) -> Registry {
    let routes = backend
        .map(|backend| BTreeMap::from([("memory".to_owned(), backend)]))
        .unwrap_or_default();
    let families = super::super::native_families(&activation_plan(FAMILIES, &routes));
    let context = NativeContext {
        database_url: url,
        home: family.home(),
        family: Some(family),
        fence: Some(fence),
        native_families: Some(&families),
        clock: Some(anchor),
    };
    let registry = Registry::new(crate::periodic::steps::groups());
    super::super::bind_natives(&registry, NATIVE_STEPS, &context, &families, hub);
    registry
}

fn job_slots(registry: &Registry) -> Result<Vec<(String, bool)>> {
    let group = registry
        .groups()
        .into_iter()
        .find(|group| group.group == GROUP)
        .context("session-expire periodic group")?;
    let mut slots = Vec::new();
    for segment in group.segments {
        match segment {
            SegmentSpec::Python { steps } => {
                slots.extend(steps.into_iter().map(|step| (step, false)));
            }
            SegmentSpec::Native { step, .. } => slots.push((step, true)),
        }
    }
    Ok(slots
        .into_iter()
        .filter(|(step, _)| [PURGE, PRUNE, PROMPTS].contains(&step.as_str()))
        .collect())
}

#[tokio::test]
async fn binds_the_dream_jobs_as_one_memory_cohort() -> Result<()> {
    let home = tempfile::tempdir()?;
    let fence = WriteFence::new(TOKEN, 1);
    let family = family(home.path(), LAZY_URL, &fence)?;
    let native = registry(&family, LAZY_URL, &fence, true, Some(RouteBackend::Native));
    assert_eq!(
        job_slots(&native)?,
        [
            (PURGE.to_owned(), true),
            (PRUNE.to_owned(), true),
            (PROMPTS.to_owned(), false)
        ],
        "only the native dream jobs replace their Python slots, in existing order",
    );

    let routes = BTreeMap::from([("memory".to_owned(), RouteBackend::Native)]);
    let owners = OwnerSnapshot::resolve(OWNER_TABLE, &activation_plan(FAMILIES, &routes), &family)?;
    let keys = STEPS.map(OwnerKey::PeriodicStep);
    for key in keys {
        assert_eq!(
            owners.native_cohort(key),
            keys,
            "both steps transfer together"
        );
    }

    let mut partial = NATIVE_STEPS.to_vec();
    partial.retain(|entry| entry.step != PRUNE);
    let families = BTreeSet::from(["memory"]);
    let context = NativeContext {
        database_url: LAZY_URL,
        home: home.path(),
        family: Some(&family),
        fence: Some(&fence),
        native_families: Some(&families),
        clock: Some(anchor),
    };
    let partial_registry = Registry::new(crate::periodic::steps::groups());
    super::super::bind_natives(&partial_registry, &partial, &context, &families, true);
    assert!(
        STEPS
            .into_iter()
            .all(|step| partial_registry.native(step).is_none())
    );
    Ok(())
}

#[tokio::test]
async fn code_defaults_proxy_compare_and_node_keep_all_three_worker_slots() -> Result<()> {
    let home = tempfile::tempdir()?;
    let fence = WriteFence::new(TOKEN, 1);
    let family = family(home.path(), LAZY_URL, &fence)?;
    for (hub, backend) in [
        (true, None),
        (true, Some(RouteBackend::Proxy)),
        (true, Some(RouteBackend::Compare)),
        (false, Some(RouteBackend::Native)),
    ] {
        let registry = registry(&family, LAZY_URL, &fence, hub, backend);
        assert_eq!(
            job_slots(&registry)?,
            [PURGE, PRUNE, PROMPTS].map(|step| (step.to_owned(), false)),
            "hub={hub}, override={backend:?}",
        );
    }
    Ok(())
}

async fn database() -> Result<RunDatabase> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    tokio::task::spawn_blocking(move || {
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
    .await?
}

async fn seed(db: &Client) -> Result<()> {
    db.execute(
        "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ($1, 1, 'fixture')",
        &[&TOKEN],
    )
    .await?;
    db.execute(
        "INSERT INTO projects (id, name) VALUES ('d3000000-0000-4000-8000-000000000001', 'Dream retention fixture')",
        &[],
    )
    .await?;
    db.execute(
        "INSERT INTO memories (id, project_id, content, dream_action, deleted_at)
         SELECT gen_random_uuid(), 'd3000000-0000-4000-8000-000000000001', label, action,
                $1::timestamptz - age * interval '1 day'
           FROM (VALUES ('delete-old', 'delete', 31), ('delete-cutoff', 'delete', 30),
                        ('review-old', 'review', 91), ('review-cutoff', 'review', 90),
                        ('review-in-window', 'review', 31), ('restored', 'delete', 31),
                        ('live', NULL, NULL)) AS rows(label, action, age)",
        &[&anchor()],
    )
    .await?;
    db.execute(
        "UPDATE memories SET deleted_at = NULL, dream_action = NULL WHERE content = 'restored'",
        &[],
    )
    .await?;
    db.execute(
        "INSERT INTO memory_dream_runs (id, status, options, created_at)
         SELECT gen_random_uuid(), status, jsonb_build_object('label', label),
                $1::timestamptz - age * interval '1 day'
           FROM (VALUES ('expired', 'completed', 11), ('equal', 'failed', 10),
                        ('active', 'running', 11), ('recent', 'partial', 9)) AS rows(label, status, age)",
        &[&anchor()],
    )
    .await?;
    Ok(())
}

async fn labels(db: &Client, sql: &str) -> Result<Vec<String>> {
    Ok(db
        .query(sql, &[])
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

struct SecondaryStores {
    graph: GraphClient,
    epoch: ConfigEpoch,
    vector_requests: Arc<Mutex<Vec<String>>>,
    server: JoinHandle<std::io::Result<()>>,
}

#[derive(Clone, Copy)]
enum Scenario {
    Normal,
    DeleteAndVectorFailure,
    GraphFailure,
    LeaseLostAfterDelete,
}

impl SecondaryStores {
    async fn open(database: &RunDatabase, ids: &[String], scenario: Scenario) -> Result<Self> {
        let graph = isolated_falkor()?.context("configure the isolated Falkor fixture")?;
        let name = format!(
            "dream_retention_{}",
            database.name().context("isolated database name")?
        );
        let config = FalkorConfig {
            host: graph.host,
            port: graph.port,
            password: Some(graph.password),
        };
        let client = GraphClient::from_config(&config, &name)
            .map_err(|_| anyhow::anyhow!("open isolated graph fixture"))?;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let graph_password = match scenario {
            Scenario::GraphFailure => Some("invalid-dream-graph-test-credential"),
            _ => config.password.as_deref(),
        };
        let settings = json!({
            "databases.falkordb.host": config.host,
            "databases.falkordb.port": config.port,
            "databases.falkordb.password": graph_password,
            "databases.falkordb.graph_name": name,
            "databases.qdrant.url": format!("http://{}", listener.local_addr()?),
            "memory.dream.enabled": false,
            "memory.dream.run_retention_days": 10,
        });
        let vector_requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&vector_requests);
        let fail_vectors = matches!(scenario, Scenario::DeleteAndVectorFailure);
        let app = Router::new().route(
            "/collections/{collection}/points/delete",
            post(move |Json(body): Json<Value>| {
                let recorded = Arc::clone(&recorded);
                async move {
                    let points = body["points"].as_array().expect("Qdrant point selector");
                    lock(&recorded).extend(
                        points
                            .iter()
                            .map(|id| id.as_str().expect("Qdrant point ID").to_owned()),
                    );
                    if fail_vectors {
                        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({})));
                    }
                    (
                        StatusCode::OK,
                        Json(json!({"result": {"status": "completed"}})),
                    )
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let mut stores = Self {
            graph: client,
            epoch: ConfigEpoch {
                revision: 1,
                active_values: Arc::new(settings.as_object().expect("fixture settings").clone()),
            },
            vector_requests,
            server,
        };
        for id in ids {
            stores
                .graph
                .query(&format!("CREATE (:Memory {{memory_id: '{id}'}})"), None)
                .map_err(|_| anyhow::anyhow!("seed isolated graph fixture"))?;
        }
        Ok(stores)
    }

    fn graph_ids(&mut self) -> Result<Vec<String>> {
        Ok(self
            .graph
            .query(
                "MATCH (m:Memory) RETURN m.memory_id AS id ORDER BY id",
                None,
            )
            .map_err(|_| anyhow::anyhow!("read isolated graph fixture"))?
            .iter()
            .map(|row| row["id"].as_str().expect("graph memory id").to_owned())
            .collect())
    }
}

impl Drop for SecondaryStores {
    fn drop(&mut self) {
        self.server.abort();
        if self.graph.delete_graph().is_err() {
            tracing::warn!("Could not delete isolated dream retention graph");
        }
    }
}

struct LogWriter(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        lock(&self.0).extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

async fn check_retention(scenario: Scenario) -> Result<usize> {
    let home = tempfile::tempdir()?;
    let fence = WriteFence::new(TOKEN, 1);
    let lazy = family(home.path(), LAZY_URL, &fence)?;
    let missing = registry(&lazy, LAZY_URL, &fence, true, Some(RouteBackend::Native));
    for name in STEPS {
        missing
            .native(name)
            .with_context(|| format!("{name} is missing its native binding"))?;
    }

    let database = database().await?;
    let (db, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
    let driver = tokio::spawn(connection);
    seed(&db).await?;
    let before = labels(&db, "SELECT id::text FROM memories ORDER BY id").await?;
    let mut stores = SecondaryStores::open(&database, &before, scenario).await?;
    let fail_delete = matches!(scenario, Scenario::DeleteAndVectorFailure);
    let lose_lease = matches!(scenario, Scenario::LeaseLostAfterDelete);
    let memory_sentinel = "dream-retention-private-memory-sentinel";
    let error_sentinel = "dream-retention-private-sql-sentinel";
    if fail_delete {
        db.execute(
            "UPDATE memories SET content = $1 WHERE content = 'delete-old'",
            &[&memory_sentinel],
        )
        .await?;
        db.batch_execute(
            "CREATE FUNCTION fixture_refuse_delete() RETURNS trigger LANGUAGE plpgsql AS $$
               BEGIN RAISE EXCEPTION 'dream-retention-private-sql-sentinel'; END $$;
             CREATE TRIGGER fixture_refuse_delete BEFORE DELETE ON memories
             FOR EACH ROW WHEN (OLD.dream_action = 'delete')
             EXECUTE FUNCTION fixture_refuse_delete();",
        )
        .await?;
    }
    if lose_lease {
        db.batch_execute(
            "CREATE FUNCTION fixture_change_epoch() RETURNS trigger LANGUAGE plpgsql AS $$
               BEGIN UPDATE deployment_runtime SET fencing_epoch = 2; RETURN OLD; END $$;
             CREATE TRIGGER fixture_change_epoch AFTER DELETE ON memories
             FOR EACH ROW WHEN (OLD.dream_action = 'delete')
             EXECUTE FUNCTION fixture_change_epoch();",
        )
        .await?;
    }
    let family = family(home.path(), database.url(), &fence)?;
    let epoch = stores.epoch.clone();
    family
        .config_publisher()
        .reload(|| async { Ok::<_, ()>(epoch) })
        .await
        .map_err(|_| anyhow::anyhow!("publish secondary store fixture settings"))?;
    let registry = registry(
        &family,
        database.url(),
        &fence,
        true,
        Some(RouteBackend::Native),
    );
    let attempt = AttemptContext {
        epoch: stores.epoch.clone(),
        utc_anchor: anchor(),
    };
    let (_stop, stop) = watch::channel(false);
    let logs = Arc::new(Mutex::new(Vec::new()));
    for name in STEPS {
        let step = registry
            .native(name)
            .with_context(|| format!("{name} is missing its native binding"))?;
        let writer = Arc::clone(&logs);
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || LogWriter(Arc::clone(&writer)))
            .finish();
        let outcome = step
            .run(NativeStop(stop.clone()), Some(&attempt), None)
            .with_subscriber(subscriber)
            .await;
        let diagnostic = format!("{outcome:?}");
        for sentinel in [memory_sentinel, error_sentinel] {
            assert!(
                !diagnostic.contains(sentinel),
                "private fixture text in step outcome"
            );
        }
        assert_eq!(outcome.ok, !lose_lease, "{name} returned the wrong status");
    }
    if fail_delete {
        let bytes = lock(&logs);
        let logs = std::str::from_utf8(&bytes)?;
        assert!(logs.contains("Dream hidden purge transaction failed"));
        for sentinel in [memory_sentinel, error_sentinel] {
            assert!(
                !logs.contains(sentinel),
                "private fixture text in purge logs"
            );
        }
    }
    let mut expected = vec![
        "delete-cutoff",
        "live",
        "restored",
        "review-cutoff",
        "review-in-window",
    ];
    if fail_delete {
        expected.insert(1, memory_sentinel);
    }
    if lose_lease {
        expected.push("review-old");
    }
    let history = if lose_lease {
        vec!["active", "equal", "expired", "recent"]
    } else {
        vec!["active", "equal", "recent"]
    };
    assert_eq!(
        labels(&db, "SELECT content FROM memories ORDER BY content").await?,
        expected
    );
    assert_eq!(
        labels(
            &db,
            "SELECT options->>'label' FROM memory_dream_runs ORDER BY 1"
        )
        .await?,
        history,
    );
    let survivors = labels(&db, "SELECT id::text FROM memories ORDER BY id").await?;
    let removed: BTreeSet<_> = before
        .iter()
        .filter(|id| !survivors.contains(id))
        .cloned()
        .collect();
    const TOMBSTONES: &str = "SELECT source_id FROM embedding_projection_changes
                             WHERE source_kind = 'memory' AND is_tombstone ORDER BY source_id";
    let tombstones = labels(&db, TOMBSTONES).await?;
    assert_eq!(tombstones.iter().cloned().collect::<BTreeSet<_>>(), removed);
    let vector_requests: BTreeSet<_> = lock(&stores.vector_requests).iter().cloned().collect();
    if lose_lease {
        // Looking up vector targets is fenced. The committed delete's tombstone
        // remains available for replay by the new owner.
        assert!(vector_requests.is_empty());
    } else {
        assert_eq!(vector_requests, removed);
    }
    if matches!(scenario, Scenario::GraphFailure) {
        assert_eq!(stores.graph_ids()?, before);
    } else {
        assert_eq!(stores.graph_ids()?, survivors);
    }

    db.execute(
        "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
        &[&TOKEN],
    )
    .await?;
    // Advancing the clock makes both remaining cutoffs and terminal rows
    // eligible, so a stale attempt could cause damage if it reached SQL.
    let later = AttemptContext {
        utc_anchor: anchor() + Duration::from_secs(2 * 86_400),
        epoch: attempt.epoch,
    };
    for name in STEPS {
        let outcome = registry
            .native(name)
            .expect("bound retention step")
            .run(NativeStop(stop.clone()), Some(&later), None)
            .await;
        assert!(!outcome.ok, "{name} accepted stale authority");
    }
    assert_eq!(
        labels(&db, "SELECT id::text FROM memories ORDER BY id").await?,
        survivors
    );
    assert_eq!(
        labels(
            &db,
            "SELECT options->>'label' FROM memory_dream_runs ORDER BY 1"
        )
        .await?,
        history,
    );
    assert_eq!(labels(&db, TOMBSTONES).await?, tombstones);
    drop(db);
    driver.await??;
    Ok(removed.len())
}

#[tokio::test]
async fn dream_hidden_purge_waits_for_an_active_window() -> Result<()> {
    let home = tempfile::tempdir()?;
    let database = database().await?;
    let (db, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
    let driver = tokio::spawn(connection);
    seed(&db).await?;
    db.execute("DELETE FROM memories WHERE content != 'delete-old'", &[])
        .await?;
    let window = "memory.dream.purge_delete_after_days";
    db.execute(
        "INSERT INTO config_store (key, value, revision) VALUES ($1, '60', 1)
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, revision = EXCLUDED.revision",
        &[&window],
    )
    .await?;
    let persisted: String = db
        .query_one(
            "SELECT value::text FROM config_store WHERE key = $1",
            &[&window],
        )
        .await?
        .get(0);
    let fence = WriteFence::new(TOKEN, 1);
    let family = family(home.path(), database.url(), &fence)?;
    let registry = registry(
        &family,
        database.url(),
        &fence,
        true,
        Some(RouteBackend::Native),
    );
    let step = registry.native(PURGE).context("bind the native purge")?;
    let (_stop, stop) = watch::channel(false);
    let snapshot = || labels(&db, "SELECT to_jsonb(m)::text FROM memories m ORDER BY id");
    let before = snapshot().await?;
    assert_eq!(before.len(), 1);

    // The next window is longer than the age of the seeded row. A pass before
    // its publication must leave the row for a later attempt to evaluate.
    for (label, epoch, expected_count) in [
        ("unpublished", ConfigEpoch::unpublished(), 0),
        (
            "active 60-day window",
            ConfigEpoch {
                revision: 1,
                active_values: Arc::new(serde_json::Map::from_iter([(
                    window.into(),
                    serde_json::from_str::<Value>(&persisted)?,
                )])),
            },
            0,
        ),
        (
            "active 30-day window",
            ConfigEpoch {
                revision: 2,
                active_values: Arc::new(serde_json::Map::from_iter([(window.into(), json!(30))])),
            },
            1,
        ),
    ] {
        family
            .config_publisher()
            .reload(|| async { Ok::<_, anyhow::Error>(epoch.clone()) })
            .await?;
        let attempt = AttemptContext {
            epoch,
            utc_anchor: anchor(),
        };
        let outcome = step
            .run(NativeStop(stop.clone()), Some(&attempt), None)
            .await;
        let after = snapshot().await?;
        if expected_count == 0 {
            assert!(after == before, "{label} changed the retained row");
        } else {
            assert!(after.is_empty(), "{label} did not purge the eligible row");
        }
        assert_eq!(
            (outcome.ok, outcome.count),
            (true, Some(expected_count)),
            "{label}"
        );
    }
    drop(db);
    driver.await??;
    Ok(())
}

#[tokio::test]
async fn malformed_delete_window_preserves_aged_hidden_memory() -> Result<()> {
    let home = tempfile::tempdir()?;
    let database = database().await?;
    let (db, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
    let driver = tokio::spawn(connection);
    seed(&db).await?;
    let fence = WriteFence::new(TOKEN, 1);
    let family = family(home.path(), database.url(), &fence)?;
    let registry = registry(
        &family,
        database.url(),
        &fence,
        true,
        Some(RouteBackend::Native),
    );
    let epoch = publish_retention_epoch(
        &family,
        1,
        json!({
            "memory.dream.enabled": true,
            "memory.dream.purge_delete_after_days": "invalid",
            "memory.dream.purge_review_after_days": 120,
        }),
    )
    .await?;
    let snapshot = || labels(&db, "SELECT to_jsonb(m)::text FROM memories m ORDER BY id");
    let before = snapshot().await?;
    assert_eq!(before.len(), 7, "including the eligible 31-day delete row");
    let (_send, stop) = watch::channel(false);
    let outcome = registry
        .native(PURGE)
        .context("bind the native purge")?
        .run(
            NativeStop(stop),
            Some(&AttemptContext {
                epoch,
                utc_anchor: anchor(),
            }),
            None,
        )
        .await;
    assert_eq!(snapshot().await?, before, "malformed window deleted a row");
    assert_eq!((outcome.ok, outcome.count), (true, Some(0)));
    drop(db);
    driver.await??;
    Ok(())
}

#[tokio::test]
async fn dream_retention_rechecks_configuration_after_admission() -> Result<()> {
    let disabled = retention_after_publication(json!({
        "memory.dream.enabled": false,
        "memory.dream.purge_delete_after_days": 30,
        "memory.dream.purge_review_after_days": 90,
        "memory.dream.run_retention_days": 10,
    }))
    .await?;
    let longer_windows = retention_after_publication(json!({
        "memory.dream.enabled": true,
        "memory.dream.purge_delete_after_days": 120,
        "memory.dream.purge_review_after_days": 120,
        "memory.dream.run_retention_days": 120,
    }))
    .await?;
    assert_eq!(
        (disabled, longer_windows),
        ((true, true, true), (true, true, true)),
        "purge and prune must skip successfully and preserve rows after disabling or extending the windows"
    );
    Ok(())
}

async fn retention_after_publication(updated: Value) -> Result<(bool, bool, bool)> {
    let home = tempfile::tempdir()?;
    let database = database().await?;
    let (db, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
    let driver = tokio::spawn(connection);
    seed(&db).await?;
    let fence = WriteFence::new(TOKEN, 1);
    let family = family(home.path(), database.url(), &fence)?;
    let registry = registry(
        &family,
        database.url(),
        &fence,
        true,
        Some(RouteBackend::Native),
    );
    let admitted = AttemptContext {
        epoch: publish_retention_epoch(
            &family,
            1,
            json!({
                "memory.dream.enabled": true,
                "memory.dream.purge_delete_after_days": 30,
                "memory.dream.purge_review_after_days": 90,
                "memory.dream.run_retention_days": 10,
            }),
        )
        .await?,
        utc_anchor: anchor(),
    };
    let memories = || labels(&db, "SELECT to_jsonb(m)::text FROM memories m ORDER BY id");
    let runs = || {
        labels(
            &db,
            "SELECT to_jsonb(r)::text FROM memory_dream_runs r ORDER BY id",
        )
    };
    let before = (memories().await?, runs().await?);
    assert_eq!((before.0.len(), before.1.len()), (7, 4));
    publish_retention_epoch(&family, 2, updated).await?;
    let (_send, stop) = watch::channel(false);
    let mut skipped = true;
    for job in [PURGE, PRUNE] {
        let outcome = registry
            .native(job)
            .context("bind the native retention job")?
            .run(NativeStop(stop.clone()), Some(&admitted), None)
            .await;
        skipped &= (outcome.ok, outcome.count) == (true, Some(0));
    }
    let memories_preserved = memories().await? == before.0;
    let runs_preserved = runs().await? == before.1;
    drop(db);
    driver.await??;
    Ok((memories_preserved, runs_preserved, skipped))
}

async fn publish_retention_epoch(
    family: &FamilyContext,
    revision: i64,
    values: Value,
) -> Result<ConfigEpoch> {
    let epoch = ConfigEpoch {
        revision,
        active_values: Arc::new(serde_json::from_value(values)?),
    };
    family
        .config_publisher()
        .reload(|| async { Ok::<_, anyhow::Error>(epoch.clone()) })
        .await?;
    assert_eq!(family.config_epoch().revision, revision);
    Ok(epoch)
}

// Oracle: worker/periodic/sessions.py:171–204. Both actions have independent
// grace windows and neither cleanup depends on memory.dream.enabled.
#[tokio::test]
async fn dream_hidden_purge_matches_python() -> Result<()> {
    assert_eq!(check_retention(Scenario::Normal).await?, 2);
    Ok(())
}

#[tokio::test]
async fn one_purge_failure_does_not_stop_review_or_history_prune() -> Result<()> {
    assert_eq!(check_retention(Scenario::DeleteAndVectorFailure).await?, 1);
    Ok(())
}

#[tokio::test]
async fn graph_outage_preserves_committed_purges_and_does_not_stop_retention() -> Result<()> {
    assert_eq!(check_retention(Scenario::GraphFailure).await?, 2);
    Ok(())
}

#[tokio::test]
async fn lease_loss_between_actions_leaves_review_and_history_untouched() -> Result<()> {
    assert_eq!(check_retention(Scenario::LeaseLostAfterDelete).await?, 1);
    Ok(())
}
