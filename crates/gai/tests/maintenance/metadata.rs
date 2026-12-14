//! Recorded public model metadata and atomic replacement contracts.

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use axum::http::{Method, StatusCode};
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_ai::providers::capabilities::coverage::{AuditFailure, CoverageAudit};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};

use super::{isolated_database, pool};

struct MetadataHost {
    status: StatusCode,
    payload: Value,
    requests: Mutex<Vec<HostRequest>>,
}

impl MetadataHost {
    fn new(payload: Value) -> Self {
        Self {
            status: StatusCode::OK,
            payload,
            requests: Mutex::default(),
        }
    }
}

impl AiHost for MetadataHost {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        self.requests.lock().unwrap().push(request);
        Box::pin(async move {
            Ok(HostResponse {
                status: self.status,
                headers: Default::default(),
                body: serde_json::to_vec(&self.payload)
                    .expect("fixture payload")
                    .into(),
            })
        })
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("metadata refresh must not invoke a process")
    }

    fn which(&self, _: &str) -> Option<PathBuf> {
        None
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

struct CommittedRowsAudit<'a> {
    pool: &'a Pool,
    snapshots: Mutex<Vec<Value>>,
}

impl CoverageAudit for CommittedRowsAudit<'_> {
    fn audit(&self) -> BoxFut<'_, Result<(), AuditFailure>> {
        Box::pin(async move {
            let snapshot = rows(self.pool).await;
            self.snapshots.lock().unwrap().push(snapshot);
            Err(AuditFailure)
        })
    }
}

// RED binds the contract here until the native metadata maintenance entry exists.
async fn refresh_metadata_for_pair(
    _: &Pool,
    _: &dyn AiHost,
    _: Option<&dyn CoverageAudit>,
) -> bool {
    false
}

async fn metadata_database() -> Option<RunDatabase> {
    tokio::task::spawn_blocking(isolated_database)
        .await
        .expect("isolated metadata database setup")
}

fn recorded_case(id: &str) -> Value {
    let corpus: Value = serde_json::from_str(include_str!(
        "../../../../tests/contracts/fixtures/ai_1c/metadata.json"
    ))
    .expect("recorded metadata corpus");
    corpus["cases"]
        .as_array()
        .expect("metadata cases")
        .iter()
        .find(|case| case["id"] == id)
        .expect("required metadata case")
        .clone()
}

fn sorted_rows(mut expected: Value) -> Value {
    expected
        .as_array_mut()
        .expect("expected row list")
        .sort_by(|left, right| left[0].as_str().cmp(&right[0].as_str()));
    expected
}

async fn rows(pool: &Pool) -> Value {
    let result = pool
        .get()
        .await
        .expect("read metadata connection")
        .query_one(
            "SELECT COALESCE(jsonb_agg(jsonb_build_array(model, context_length,
                    max_completion_tokens, reasoning_present, reasoning_supported_efforts,
                    reasoning_default_effort, reasoning_default_enabled, reasoning_mandatory,
                    source) ORDER BY model), '[]'::jsonb)::text FROM model_metadata",
            &[],
        )
        .await
        .expect("read committed model metadata");
    let encoded: String = result.get(0);
    serde_json::from_str(&encoded).expect("read model metadata JSON")
}

#[tokio::test]
async fn metadata_refresh_keeps_snapshot_on_empty_failed_or_timed_out() {
    let Some(database) = metadata_database().await else {
        return;
    };
    let pool = pool(database.url());
    pool.get()
        .await
        .expect("seed metadata connection")
        .execute(
            "INSERT INTO model_metadata (model, context_length) VALUES ('custom/old', 8192)",
            &[],
        )
        .await
        .expect("seed prior metadata snapshot");
    let previous = rows(&pool).await;
    assert_eq!(previous[0][0], "custom/old");
    let empty = MetadataHost::new(recorded_case("metadata_empty")["kwargs"]["payload"].clone());
    assert!(!refresh_metadata_for_pair(&pool, &empty, None).await);
    assert_eq!(rows(&pool).await, previous);
    let case = recorded_case("model_metadata_refresh");
    let payload = &case["kwargs"]["payload"];
    let mut failed = MetadataHost::new(payload.clone());
    failed.status = StatusCode::SERVICE_UNAVAILABLE;
    assert!(!refresh_metadata_for_pair(&pool, &failed, None).await);
    assert_eq!(rows(&pool).await, previous);

    let blocked = MetadataHost::new(payload.clone());
    let outcome = pool
        .transaction(None, async |tx| {
            tx.execute("LOCK TABLE model_metadata IN ACCESS EXCLUSIVE MODE", &[])
                .await?;
            Ok::<_, TransactionError>(
                tokio::time::timeout(
                    Duration::from_secs(7),
                    refresh_metadata_for_pair(&pool, &blocked, None),
                )
                .await,
            )
        })
        .await
        .expect("hold and release the isolated metadata write lock");
    assert!(!outcome.expect("refresh returns within its write budget"));
    assert_eq!(rows(&pool).await, previous);

    let host = MetadataHost::new(payload.clone());
    assert!(
        refresh_metadata_for_pair(&pool, &host, None).await,
        "nonempty metadata replaces the snapshot"
    );
    assert_eq!(
        rows(&pool).await,
        sorted_rows(case["expect"]["result"]["rows"].clone())
    );
}

#[tokio::test]
async fn metadata_parser_keeps_context_and_nullable_reasoning() {
    let Some(database) = metadata_database().await else {
        return;
    };
    let pool = pool(database.url());
    let duplicate = recorded_case("metadata_duplicate_context");
    let mut payload = duplicate["kwargs"]["payload"].clone();
    payload["data"]
        .as_array_mut()
        .expect("recorded entries")
        .extend([
            json!(false),
            json!({"id": "custom/negative", "context_length": -1}),
            json!({"id": "custom/non-integer", "context_length": true}),
            json!({"id": "custom/null", "context_length": 3, "reasoning": null}),
            json!({"id": "custom/empty", "context_length": 4, "top_provider": [],
            "reasoning": {"supported_efforts": [], "default_effort": " ", "mandatory": true}}),
        ]);
    let host = MetadataHost::new(payload);
    assert!(
        refresh_metadata_for_pair(&pool, &host, None).await,
        "valid metadata rows are published"
    );
    let mut expected = duplicate["expect"]["result"]["rows"].clone();
    expected
        .as_array_mut()
        .expect("recorded duplicate result")
        .extend([
            json!([
                "custom/null",
                3,
                null,
                false,
                null,
                null,
                null,
                null,
                "registry"
            ]),
            json!([
                "custom/empty",
                4,
                null,
                true,
                [],
                null,
                null,
                true,
                "registry"
            ]),
        ]);
    assert_eq!(rows(&pool).await, sorted_rows(expected));
}

#[tokio::test]
async fn metadata_fetch_does_not_inherit_endpoint_credentials() {
    let Some(database) = metadata_database().await else {
        return;
    };
    let pool = pool(database.url());
    let case = recorded_case("model_metadata_refresh");
    let host = MetadataHost::new(case["kwargs"]["payload"].clone());
    let refreshed = refresh_metadata_for_pair(&pool, &host, None).await;
    assert!(refreshed, "public metadata refresh succeeds");
    let requests = host.requests.lock().unwrap();
    let [request] = requests.as_slice() else {
        panic!("one public metadata request")
    };
    assert_eq!(request.method, Method::GET);
    assert_eq!(
        request.url,
        case["expect"]["result"]["registry_url"].as_str().unwrap()
    );
    assert!(request.headers.is_empty());
    assert!(request.body.is_empty());
    assert_eq!(request.timeouts.connect, Duration::from_secs(10));
    assert_eq!(request.timeouts.read, Duration::from_secs(10));
}

#[tokio::test]
async fn metadata_audits_only_after_successful_commit() {
    let Some(database) = metadata_database().await else {
        return;
    };
    let pool = pool(database.url());
    let audit = CommittedRowsAudit {
        pool: &pool,
        snapshots: Mutex::default(),
    };
    let empty = MetadataHost::new(recorded_case("metadata_empty")["kwargs"]["payload"].clone());
    assert!(!refresh_metadata_for_pair(&pool, &empty, Some(&audit)).await);
    assert!(audit.snapshots.lock().unwrap().is_empty());
    let case = recorded_case("model_metadata_refresh");
    let host = MetadataHost::new(case["kwargs"]["payload"].clone());
    assert!(
        refresh_metadata_for_pair(&pool, &host, Some(&audit)).await,
        "audit failure cannot undo committed refresh"
    );
    let expected = sorted_rows(case["expect"]["result"]["rows"].clone());
    assert_eq!(*audit.snapshots.lock().unwrap(), vec![expected.clone()]);
    assert_eq!(rows(&pool).await, expected);
}
