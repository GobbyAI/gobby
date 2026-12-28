//! Private write paths, exercised on a migrated clone with a real deployment epoch.
use std::{path::PathBuf, sync::Arc, time::Duration};

use gobby_core::{
    family::{
        ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, FramePublisher,
        PublishRefused, config_channel,
    },
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    schema::{SchemaRunner, schema_identity},
    write_fence::WriteFence,
};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{check_test_hub, database_url_for_tests},
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::store::MemoryStore;

pub const PROJECT: Uuid = Uuid::from_u128(0x7730_0000_0000_4000_8000_0000_0000_0001);
pub const SOURCE: Uuid = Uuid::from_u128(0x7730_0000_0000_4000_8000_0000_0000_0002);
pub const TARGET: Uuid = Uuid::from_u128(0x7730_0000_0000_4000_8000_0000_0000_0003);
const DEPLOYMENT: &str = "memory-write-fixture";

struct NoPublisher;

impl FramePublisher for NoPublisher {
    fn publish_frames(&self, _: &Value, _: Vec<String>) -> Result<(), PublishRefused> {
        Err(PublishRefused)
    }
}

pub struct Fixture {
    pub pool: Arc<Pool>,
    pub store: MemoryStore,
    pub context: FamilyContext,
    _database: RunDatabase,
}

impl Fixture {
    pub async fn new() -> Self {
        let database = tokio::task::spawn_blocking(|| {
            let url = database_url_for_tests().expect("set the isolated test hub URL");
            let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
                .expect("validate the isolated hub");
            let identity = schema_identity();
            let database = start_migrated_run_database(
                &guard,
                identity.runner_protocol_version,
                &identity.root_hash,
                |url| {
                    let mut connection = connect_readwrite_without_grant(url)?;
                    SchemaRunner::new(&mut connection, "public")?.apply()?;
                    Ok(())
                },
            )
            .expect("clone migrated memory database");
            connect_readwrite_without_grant(database.url())
                .expect("connect to the clone")
                .batch_execute(
                    "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                     VALUES ('memory-write-fixture', 1, 'fixture');
                     INSERT INTO projects (id, name) VALUES ('77300000-0000-4000-8000-000000000001', 'Fixture');
                     INSERT INTO memories (id, project_id, content, vector_needs_reindex, graph_processed)
                     VALUES
                       ('77300000-0000-4000-8000-000000000002', '77300000-0000-4000-8000-000000000001', 'Source', false, true),
                       ('77300000-0000-4000-8000-000000000003', '77300000-0000-4000-8000-000000000001', 'Target', false, true);
                     INSERT INTO memory_crossrefs (source_id, target_id, similarity)
                     VALUES ('77300000-0000-4000-8000-000000000002', '77300000-0000-4000-8000-000000000003', 0.5);",
                )
                .expect("seed the clone");
            database
        })
        .await
        .expect("join database setup");
        let pool = Arc::new(
            Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 4,
                    application_name: "gobby-gdaemon-memory-write-fence-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )
            .expect("build the private pool")
            .with_fence(WriteFence::new(DEPLOYMENT, 1)),
        );
        let context = context(&pool, ConfigEpoch::unpublished());
        let store = MemoryStore::new(Arc::clone(&pool), context.clone());
        Self {
            pool,
            store,
            context,
            _database: database,
        }
    }

    pub async fn execute(&self, sql: &str) {
        self.pool
            .get()
            .await
            .expect("fixture connection")
            .batch_execute(sql)
            .await
            .expect("change the clone");
    }

    pub async fn state(&self, sql: &str) -> String {
        self.pool
            .get()
            .await
            .expect("fixture connection")
            .query_one(sql, &[])
            .await
            .expect("read the clone")
            .get(0)
    }

    pub async fn supersede(&self) {
        self.execute("UPDATE deployment_runtime SET fencing_epoch = 2")
            .await;
        self.pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));
    }

    /// A successor has already rebound the shared pool. The old task must keep epoch one
    /// across any spawn. Repeat the same operation as the successor to prove it can write.
    pub async fn check(&self, sql: &str, write: impl AsyncFn()) -> String {
        let before = self.state(sql).await;
        let stale = self.pool.capture_fence();
        self.supersede().await;
        stale.clone().scope(write()).await;
        assert_eq!(self.state(sql).await, before, "stale write committed");
        assert!(stale.refused(), "write never reached the fence");
        self.pool.revoke_fence();
        let revoked = self.pool.capture_fence();
        revoked.clone().scope(write()).await;
        assert_eq!(self.state(sql).await, before, "revoked write committed");
        assert!(revoked.refused(), "revoked write never reached the fence");
        self.pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));
        write().await;
        self.state(sql).await
    }
}

pub fn context(pool: &Arc<Pool>, epoch: ConfigEpoch) -> FamilyContext {
    let mut extensions = Extensions::new();
    extensions.insert(crate::graph::MaintenanceCoordination::default());
    let (config_publisher, config) = config_channel(epoch);
    FamilyContext::new(ContextParts {
        publisher: Arc::new(NoPublisher),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::clone(pool)),
        config,
        home: PathBuf::new(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions,
    })
}

#[tokio::test]
async fn surface() {
    let fixture = Fixture::new().await;
    let rows = [json!({"id": SOURCE})];
    let count = fixture
        .check(
            "SELECT coalesce(surfaced_count, 0)::text FROM memories WHERE content = 'Source'",
            async || {
                let _ = fixture.store.surface(&rows, 0.0).await;
            },
        )
        .await;
    assert_eq!(count, "1");
}
