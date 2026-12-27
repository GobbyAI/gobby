//! The `runtime` family's route table and native `GET /api/config/effective`.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, ensure};
use axum::Router;
use axum::body::Body;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::request::Parts;
use axum::http::{Method, Request, Response, StatusCode};
use futures_util::FutureExt;
use gobby_core::admission::{self, Admission, CallerClass};
use gobby_core::grant::deployment_token;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{ProxiedCheck, RouteFamily};
use gobby_runtime::{NATIVE_ROUTES, NativeConfigPatch, RuntimeFamily};
use gobby_test_support::hub_guard::{GuardMode, check_test_hub};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio_postgres::{Client, NoTls};
use tower_service::Service;
use uuid::Uuid;

/// The production migration, applied to a per-test schema.
const MIGRATION: &str =
    include_str!("../../gcore/assets/schema/migrations/469_config_active_state.sql");

/// The daemon role as `crates/gcore/assets/schema/baseline.sql` creates it: the
/// same idempotent create and attributes, under the `pg_authid` lock the schema
/// runner takes before the baseline. Roles are cluster-wide, so that lock keeps
/// this setup and a concurrent baseline in turn. A fresh hub gets this role from
/// the baseline; the isolated test hub needs it before migration 469's grant and
/// the schema grant in `database_case` can run.
const DAEMON_ROLE: &str = "LOCK TABLE pg_catalog.pg_authid IN SHARE ROW EXCLUSIVE MODE;
DO $roles$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'gobby_daemon_runtime') THEN
        CREATE ROLE gobby_daemon_runtime;
    END IF;
    ALTER ROLE gobby_daemon_runtime
        NOLOGIN NOSUPERUSER INHERIT NOCREATEROLE NOCREATEDB
        NOREPLICATION NOBYPASSRLS;
END
$roles$;";

struct TestDb {
    admin: Client,
    schema: String,
    url: String,
}

impl TestDb {
    async fn publish(&self, token: &str, revision: i64, state: &Value) -> Result<()> {
        self.admin
            .execute(
                &format!(
                    "INSERT INTO {}.config_active_state (deployment_token, revision, state) \
                     VALUES ($1, $2, $3::text::jsonb)",
                    self.schema
                ),
                &[&token, &revision, &state.to_string()],
            )
            .await?;
        Ok(())
    }
}

// Each case owns a fresh schema on the protected test hub, created from the
// production migration and readable by the pool's `gobby_daemon_runtime` role.
async fn database_case(case: impl AsyncFnOnce(&TestDb) -> Result<()>) -> Result<()> {
    let Ok(url) = std::env::var("DATABASE_URL") else {
        eprintln!("DATABASE_URL unset; skipping isolated PostgreSQL runtime-family test");
        return Ok(());
    };
    ensure!(
        std::env::var("GOBBY_TEST_PROTECT").as_deref() == Ok("1"),
        "runtime-family tests require the protected isolated test hub"
    );
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    ensure!(
        guard.mode == GuardMode::TestHub,
        "runtime-family tests require the isolated test hub database"
    );
    let config: tokio_postgres::Config = url.parse()?;
    let (admin, connection) = config.connect(NoTls).await?;
    let driver = tokio::spawn(connection);
    let schema = format!("test_rust_runtime_{}", Uuid::new_v4().simple());
    admin
        .batch_execute(&format!(
            "{DAEMON_ROLE}
CREATE SCHEMA {schema}; GRANT USAGE ON SCHEMA {schema} TO gobby_daemon_runtime; {}",
            MIGRATION.replace("public.", &format!("{schema}."))
        ))
        .await?;
    let separator = if url.contains('?') { '&' } else { '?' };
    let db = TestDb {
        admin,
        url: format!("{url}{separator}options=-csearch_path%3D{schema}"),
        schema,
    };
    let outcome = AssertUnwindSafe(case(&db)).catch_unwind().await;
    let cleanup = db
        .admin
        .batch_execute(&format!("DROP SCHEMA {} CASCADE", db.schema))
        .await;
    drop(db);
    driver.abort();
    let _ = driver.await;
    match outcome {
        Ok(result) => {
            cleanup?;
            result
        }
        Err(panic) => {
            if let Err(error) = cleanup {
                eprintln!("runtime-family test cleanup failed: {error}");
            }
            std::panic::resume_unwind(panic)
        }
    }
}

fn pool(url: &str) -> Result<Arc<Pool>> {
    Ok(Arc::new(Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-runtime-config-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?))
}

/// A pool whose every checkout fails: nothing listens on its port.
fn unreachable_pool() -> Result<Arc<Pool>> {
    let port = std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port();
    pool(&format!(
        "postgresql://gobby_test@127.0.0.1:{port}/gobby_test?sslmode=disable"
    ))
}

/// A published state document whose only populated part is `active_values`.
fn document(active_values: Value) -> Value {
    json!({
        "desired_values": {},
        "active_values": active_values,
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {},
        "desired_bindings": {},
        "active_bindings": {},
    })
}

/// A request as the front door hands it to the family, with `caller` admitted.
fn request(method: Method, path: &str, caller: Option<admission::Caller>) -> Request<Body> {
    let native_config_patch = method == Method::PATCH && path == "/api/config/values";
    let builder = Request::builder().method(method).uri(path);
    let builder = if native_config_patch {
        builder.extension(NativeConfigPatch)
    } else {
        builder
    };
    let builder = match caller {
        None => builder,
        Some(caller) => builder.extension(Admission::Admitted(caller)),
    };
    builder.body(Body::empty()).expect("request")
}

fn parts(method: Method, path: &str, caller: Option<admission::Caller>) -> Parts {
    request(method, path, caller).into_parts().0
}

/// The admitted caller of `class` from `admitted_callers`.
fn caller_of(class: CallerClass) -> admission::Caller {
    admitted_callers()
        .into_iter()
        .find(|caller| caller.class() == class)
        .expect("an admitted caller of every class")
}

fn claims(family: &RuntimeFamily, parts: &Parts) -> bool {
    <RuntimeFamily as RouteFamily<()>>::claims(family, parts)
}

/// A concrete path for an axum 0.8 route pattern.
fn concrete(pattern: &str) -> String {
    pattern
        .split('/')
        .map(|segment| {
            if segment.starts_with("{*") {
                "rest/of/path"
            } else if segment.starts_with('{') {
                "segment"
            } else {
                segment
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

async fn call(family: &RuntimeFamily, request: Request<Body>) -> Response<Body> {
    let mut router: Router = <RuntimeFamily as RouteFamily<()>>::router(family);
    match router.call(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    }
}

fn effective() -> Request<Body> {
    request(
        Method::GET,
        "/api/config/effective",
        Some(caller_of(CallerClass::ApiKey)),
    )
}

async fn json_body(response: Response<Body>) -> Value {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    serde_json::from_slice(&bytes).expect("json body")
}

#[tokio::test]
async fn schema_serves_the_public_contract_projection() -> Result<()> {
    let home = tempfile::tempdir()?;
    let family = RuntimeFamily::new(unreachable_pool()?, home.path().to_owned());
    let response = call(
        &family,
        request(
            Method::GET,
            "/api/config/schema",
            Some(caller_of(CallerClass::ApiKey)),
        ),
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[CONTENT_TYPE], "application/json");
    let body = json_body(response).await;
    assert_eq!(body, gobby_core::config::public_config_schema());
    assert_eq!(body.as_object().map(serde_json::Map::len), Some(4));
    assert_eq!(
        body["properties"].as_object().map(serde_json::Map::len),
        Some(564)
    );
    Ok(())
}

#[tokio::test]
async fn effective_config_matches_python_projection() -> Result<()> {
    database_case(async |db| {
        let home = tempfile::tempdir()?;
        let path = std::env::var("PATH")?;
        let state = json!({
            "desired_values": {"ai.embeddings.dim": 1024, "ai.embeddings.model": "desired-only"},
            "active_values": {
                "ai.embeddings.dim": 768,
                "ai.embeddings.model": "nomic-embed-text",
                "ai.embeddings.query_prefix": "recherche : é",
                "ai.embeddings.routing": "${PATH}",
                "ai.embeddings.timeout_seconds": 2.5,
                "databases.falkordb.host": null,
                "databases.falkordb.port": 16379,
                "databases.qdrant.url": "${GOBBY_RUNTIME_TEST_UNSET:-http://localhost:6333}",
                "indexing.respect_gitignore": false,
                "databases.falkordb.password": "never-exported",
                "test_mode": true,
            },
            "desired_overrides": {"ai.embeddings.dim": 1024},
            "pending_restart_keys": ["ai.embeddings.dim"],
            "failed_live_keys": {
                "indexing.respect_gitignore": {"revision": 6, "subscriber": "indexer"},
            },
            "desired_bindings": {},
            "active_bindings": {
                "databases.falkordb.password": {
                    "reference": "$secret:falkordb_password",
                    "fingerprint": "f1",
                    "sealed": "c2VhbGVk",
                },
            },
        });
        db.publish(&deployment_token(home.path()), 7, &state)
            .await?;
        let family = RuntimeFamily::new(pool(&db.url)?, home.path().to_owned());

        let response = call(&family, effective()).await;

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[CONTENT_TYPE], "application/json");
        assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
        // Active values only, machine keys only, null skipped, non-strings in
        // `json.dumps` form, strings verbatim, and `${…}` expanded.
        assert_eq!(
            json_body(response).await,
            json!({
                "revision": 7,
                "config": {
                    "ai.embeddings.dim": "768",
                    "ai.embeddings.model": "nomic-embed-text",
                    "ai.embeddings.query_prefix": "recherche : é",
                    "ai.embeddings.routing": path,
                    "ai.embeddings.timeout_seconds": "2.5",
                    "databases.falkordb.port": "16379",
                    "databases.qdrant.url": "http://localhost:6333",
                    "indexing.respect_gitignore": "false",
                },
            })
        );
        Ok(())
    })
    .await
}

const CONFIG_EXPORT_YAML: &str =
    "databases:\n  falkordb:\n    password: '********'\n    port: 16379\n";

async fn seed_config_documents(db: &TestDb, home: &std::path::Path) -> Result<RuntimeFamily> {
    let mut state = document(json!({"databases.falkordb.port": 6379}));
    state["desired_overrides"] = json!({
        "databases.falkordb.password": "$secret:fixture_reference",
        "databases.falkordb.port": 16379,
        "ui_settings.theme": "dark",
    });
    db.publish(&deployment_token(home), 7, &state).await?;
    Ok(RuntimeFamily::new(pool(&db.url)?, home.to_owned()))
}

async fn assert_native_config_document(method: Method, path: &str) -> Result<()> {
    database_case(async |db| {
        let home = tempfile::tempdir()?;
        let family = seed_config_documents(db, home.path()).await?;
        let request = request(method, path, Some(caller_of(CallerClass::ApiKey)));
        let (parts, body) = request.into_parts();
        assert!(claims(&family, &parts), "runtime must claim {path}");
        let response = call(&family, Request::from_parts(parts, body)).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[CONTENT_TYPE], "application/json");
        assert_eq!(
            json_body(response).await,
            json!({"revision": 7, "content": CONFIG_EXPORT_YAML})
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn config_document_template_serves_masked_desired_overrides() {
    let outcome = assert_native_config_document(Method::GET, "/api/config/template").await;
    assert!(outcome.is_ok(), "{outcome:?}");
}

#[tokio::test]
async fn config_document_export_serves_masked_desired_overrides() {
    let outcome = assert_native_config_document(Method::POST, "/api/config/export").await;
    assert!(outcome.is_ok(), "{outcome:?}");
}

#[tokio::test]
async fn config_document_export_verifies_current_revision_in_compare() -> Result<()> {
    database_case(async |db| {
        let home = tempfile::tempdir()?;
        let family = seed_config_documents(db, home.path()).await?;
        let parts = parts(
            Method::POST,
            "/api/config/export",
            Some(caller_of(CallerClass::ApiKey)),
        );
        let cases = [
            (7, CONFIG_EXPORT_YAML, ProxiedCheck::Verified),
            (7, "{}\n", ProxiedCheck::Mismatch("/content".into())),
            (6, "{}\n", ProxiedCheck::Skipped),
        ];
        for (revision, content, expected) in cases {
            let response = serde_json::to_vec(&json!({"revision": revision, "content": content}))?;
            let actual = <RuntimeFamily as RouteFamily<()>>::check_proxied(
                &family,
                &parts,
                b"",
                StatusCode::OK,
                &response,
            )
            .await;
            assert_eq!(actual, expected, "export revision {revision}");
        }
        Ok(())
    })
    .await
}

const REPLACEMENT_YAML: &str = "logging:\n  level: debug\n";

async fn config_document_write_fixture(
    db: &super::common::TestDb,
    home: &std::path::Path,
) -> Result<Arc<Pool>> {
    let pool = super::common::pool(&db.url)?;
    let client = pool.get().await?;
    let revision = super::common::CONFIG_REVISION;
    client
        .execute("UPDATE config_state SET revision = $1", &[&revision])
        .await?;
    for (key, value) in [
        ("logging.backup_count", "7"),
        ("ui_settings.theme", r#""dark""#),
    ] {
        client.execute(
            "INSERT INTO config_store (key, value, source, revision) VALUES ($1, $2, 'seed', $3)",
            &[&key, &value, &revision],
        ).await?;
    }
    let token = deployment_token(home);
    db.seed_deployment(&token).await?;
    db.publish(&token, &json!({"logging.backup_count": 7}))
        .await?;
    client.execute(
        "UPDATE config_active_state SET state = state || $2::text::jsonb WHERE deployment_token = $1",
        &[&token, &json!({
            "desired_values": {"logging.backup_count": 7, "ui_settings.theme": "dark"},
            "desired_overrides": {"logging.backup_count": 7, "ui_settings.theme": "dark"}
        }).to_string()],
    ).await?;
    drop(client);
    Ok(pool)
}

fn config_document_write_request(
    method: Method,
    path: &str,
    expected_revision: i64,
    content: &str,
) -> Result<Request<Body>> {
    Ok(Request::builder()
        .method(method)
        .uri(path)
        .header(CONTENT_TYPE, "application/json")
        .extension(super::common::api_key_admission())
        .body(Body::from(serde_json::to_vec(&json!({
            "expected_revision": expected_revision,
            "content": content
        }))?))?)
}

async fn document_store(pool: &Pool) -> Result<(i64, Vec<(String, String, i64)>)> {
    let client = pool.get().await?;
    let revision = client
        .query_one("SELECT revision FROM config_state WHERE id = true", &[])
        .await?
        .try_get(0)?;
    let rows = client
        .query(
            "SELECT key, value, revision FROM config_store ORDER BY key",
            &[],
        )
        .await?;
    Ok((
        revision,
        rows.iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?)))
            .collect::<Result<_>>()?,
    ))
}

#[tokio::test]
async fn invalid_stored_hook_timing_rejects_unrelated_save_and_allows_atomic_repair() -> Result<()>
{
    use gobby_core::config::hook_inbox::{BUDGET_KEY, HARD_LIMIT_KEY, POLL_KEY};
    use gobby_core::json::Json;
    use gobby_runtime::config_write::{ConfigWrite, ConfigWriteError, commit};
    use gobby_runtime::secrets::SecretStore;
    use gobby_runtime::validation::candidate::ConfigPatch;

    super::common::database_case(async |db| {
        let home = tempfile::tempdir()?;
        let pool = config_document_write_fixture(db, home.path()).await?;
        let revision = super::common::CONFIG_REVISION;
        let client = pool.get().await?;
        for (key, value) in [(POLL_KEY, "6000"), (BUDGET_KEY, "5.0"), (HARD_LIMIT_KEY, "4.0")] {
            client.execute(
                "INSERT INTO config_store (key, value, source, revision) VALUES ($1, $2, 'seed', $3)",
                &[&key, &value, &revision],
            ).await?;
        }
        drop(client);
        let before = document_store(&pool).await?;
        let store = SecretStore::new(Arc::clone(&pool), home.path().to_owned());
        let unrelated = ConfigPatch {
            values: vec![("logging.backup_count".into(), Json::parse("8")?)],
            unset: Default::default(),
            secrets: Vec::new(),
        };
        let write = ConfigWrite {
            patch: &unrelated,
            expected_revision: revision,
            source: "test",
            allow_internal: false,
            namespace: None,
        };
        let answer = commit(&pool, &store, &write).await;
        assert!(matches!(&answer, Err(ConfigWriteError::Invalid { message, .. })
            if message.contains(POLL_KEY) && message.contains(HARD_LIMIT_KEY)), "{answer:?}");
        assert_eq!(document_store(&pool).await?, before);

        let values = [(POLL_KEY, "80"), (BUDGET_KEY, "0.08"), (HARD_LIMIT_KEY, "0.1")];
        let repair = ConfigPatch {
            values: values.iter().map(|(key, value)| {
                Ok(((*key).to_owned(), Json::parse(value)?))
            }).collect::<Result<_>>()?,
            unset: Default::default(),
            secrets: Vec::new(),
        };
        let committed = commit(&pool, &store, &ConfigWrite { patch: &repair, ..write }).await?;
        assert_eq!(committed.revision, revision + 1);
        assert_eq!(committed.changed, values.map(|(key, _)| key.to_owned()).into());
        let (current, rows) = document_store(&pool).await?;
        assert_eq!(current, committed.revision);
        for (key, value) in values {
            assert!(rows.contains(&(key.to_owned(), value.to_owned(), current)), "{rows:?}");
        }
        Ok(())
    }).await
}

async fn assert_native_document_replacement(method: Method, path: &str) -> Result<()> {
    super::common::database_case(async |db| {
        let home = tempfile::tempdir()?;
        let config_file = home.path().join("config.yaml");
        let original_yaml = "# The database owns config writes\n";
        std::fs::write(&config_file, original_yaml)?;
        let pool = config_document_write_fixture(db, home.path()).await?;
        let family = RuntimeFamily::new(Arc::clone(&pool), home.path().to_owned());
        let (revision, before) = document_store(&pool).await?;
        let valid =
            config_document_write_request(method.clone(), path, revision, REPLACEMENT_YAML)?;
        let (parts, body) = valid.into_parts();
        assert!(
            claims(&family, &parts),
            "runtime must claim {path} for document writes"
        );

        let malformed = config_document_write_request(method.clone(), path, revision, "- debug\n")?;
        let response = call(&family, malformed).await;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            json_body(response).await["error"]["path"],
            json!(["content"])
        );
        let stale = config_document_write_request(method, path, revision - 1, REPLACEMENT_YAML)?;
        let response = call(&family, stale).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            json_body(response).await["error"]["actual_revision"],
            revision
        );
        assert_eq!(document_store(&pool).await?, (revision, before));

        let response = call(&family, Request::from_parts(parts, body)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let answer = json_body(response).await;
        assert_eq!(answer["committed"], true);
        assert_eq!(answer["revision"], revision + 1);
        assert_eq!(
            answer["changed_keys"],
            json!(["logging.backup_count", "logging.level"])
        );
        assert_eq!(
            document_store(&pool).await?,
            (
                revision + 1,
                vec![
                    ("logging.level".into(), r#""debug""#.into(), revision + 1),
                    ("ui_settings.theme".into(), r#""dark""#.into(), revision),
                ]
            )
        );
        assert_eq!(std::fs::read_to_string(&config_file)?, original_yaml);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn config_document_write_template_replaces_only_daemon_overrides() {
    let outcome = assert_native_document_replacement(Method::PUT, "/api/config/template").await;
    assert!(outcome.is_ok(), "{outcome:?}");
}

#[tokio::test]
async fn config_document_write_import_replaces_only_daemon_overrides() {
    let outcome = assert_native_document_replacement(Method::POST, "/api/config/import").await;
    assert!(outcome.is_ok(), "{outcome:?}");
}

const ENDPOINTS: &str = "ai.generation.endpoints";

/// Stored rows for a probed responses endpoint `fixture`, whose key is a secret, and a
/// probed chat-completions endpoint `plain` that stores no `wire_api`.
const ENDPOINT_ROWS: [(&str, &str); 11] = [
    ("fixture.api_base", r#""https://example.invalid/v1""#),
    ("fixture.model", r#""fixture-model""#),
    ("fixture.wire_api", r#""responses""#),
    ("fixture.api_key", r#""$secret:fixture_endpoint""#),
    ("fixture.probed_model", r#""fixture-served""#),
    ("fixture.input_modalities", r#"["text"]"#),
    ("fixture.probed_json", "true"),
    ("fixture.probed_tools", "true"),
    ("plain.api_base", r#""https://plain.invalid/v1""#),
    ("plain.model", r#""plain-model""#),
    ("plain.probed_model", r#""plain-served""#),
];

/// The two endpoints as an export writes them, with the masked key.
const ENDPOINT_YAML: &str = "ai:\n  generation:\n    endpoints:\n      fixture:\n        api_base: https://example.invalid/v1\n        model: fixture-model\n        wire_api: responses\n        api_key: '********'\n        probed_model: fixture-served\n        input_modalities:\n        - text\n        probed_json: true\n        probed_tools: true\n      plain:\n        api_base: https://plain.invalid/v1\n        model: plain-model\n        probed_model: plain-served\n";

/// The document fixture plus [`ENDPOINT_ROWS`] and the secret `fixture.api_key` names,
/// kept under a temporary key in `home`.
async fn endpoint_fixture(db: &super::common::TestDb, home: &std::path::Path) -> Result<Arc<Pool>> {
    let pool = config_document_write_fixture(db, home).await?;
    let store = gobby_runtime::secrets::SecretStore::new(Arc::clone(&pool), home.to_owned());
    store.ensure_ready().await?;
    pool.transaction(None, async |tx| {
        gobby_runtime::secret_write::set(
            tx,
            &store,
            "fixture_endpoint",
            "fixture-key",
            "general",
            None,
        )
        .await
    })
    .await?;
    let client = pool.get().await?;
    for (field, value) in ENDPOINT_ROWS {
        client.execute(
            "INSERT INTO config_store (key, value, source, revision) VALUES ($1, $2, 'seed', $3)",
            &[&format!("{ENDPOINTS}.{field}"), &value, &super::common::CONFIG_REVISION],
        ).await?;
    }
    Ok(pool)
}

fn native_patch(revision: i64, values: Value, unset: Value) -> Result<Request<Body>> {
    Ok(Request::builder()
        .method(Method::PATCH)
        .uri("/api/config/values")
        .header(CONTENT_TYPE, "application/json")
        .extension(super::common::api_key_admission())
        .extension(NativeConfigPatch)
        .body(Body::from(serde_json::to_vec(
            &json!({"expected_revision": revision, "values": values, "unset": unset}),
        )?))?)
}

/// Python's `probe_required` body.
fn probe_required(message: &str, path: &[&str], action: &str) -> Value {
    json!({"error": {
        "code": "probe_required", "message": message, "path": path,
        "retryable": false, "action": action,
    }})
}

async fn stored_value(pool: &Pool, field: &str) -> Result<Option<String>> {
    let key = format!("{ENDPOINTS}.{field}");
    let row = pool
        .get()
        .await?
        .query_opt("SELECT value FROM config_store WHERE key = $1", &[&key])
        .await?;
    Ok(row.map(|row| row.get(0)))
}

#[tokio::test]
async fn config_patch_enforces_endpoint_probe_evidence() -> Result<()> {
    super::common::database_case(async |db| {
        let home = tempfile::tempdir()?;
        let pool = endpoint_fixture(db, home.path()).await?;
        let family = RuntimeFamily::new(Arc::clone(&pool), home.path().to_owned());
        let revision = super::common::CONFIG_REVISION;
        let activate = |name: &str| format!("/api/config/generation-endpoints/{name}/activate");
        let unprobed = |name: &str| {
            format!("Responses endpoint '{name}' must be saved through {}", activate(name))
        };
        let forged = |field: &str, name: &str| {
            format!(
                "Probe evidence '{field}' for endpoint '{name}' is activation-owned; save it through {}",
                activate(name),
            )
        };
        let fixture_path = ["values", "ai", "generation", "endpoints", "fixture"];
        let before = document_store(&pool).await?;
        let refusals = [
            // The revision is checked before either guard.
            (revision - 1, json!({"ai.generation.endpoints.fixture.model": "other"}), json!([]), StatusCode::CONFLICT, None),
            // Without a wire_api in the request, the stored one decides and the endpoint is named.
            (revision, json!({"ai.generation.endpoints.fixture.model": "other"}), json!([]), StatusCode::UNPROCESSABLE_ENTITY,
                Some(probe_required(&unprobed("fixture"), &fixture_path, &activate("fixture")))),
            // An unset key is reported at its own path.
            (revision, json!({}), json!(["ai.generation.endpoints.fixture.wire_api"]), StatusCode::UNPROCESSABLE_ENTITY,
                Some(probe_required(&unprobed("fixture"), &["values", "ai", "generation", "endpoints", "fixture", "wire_api"], &activate("fixture")))),
            // A requested wire_api is reported at its request path.
            (revision, json!({"ai": {"generation": {"endpoints": {"plain": {"wire_api": "responses"}}}}}), json!([]), StatusCode::UNPROCESSABLE_ENTITY,
                Some(probe_required(&unprobed("plain"), &["values", "ai", "generation", "endpoints", "plain", "wire_api"], &activate("plain")))),
            // Both guards apply; the unprobed one runs first on PATCH.
            (revision, json!({"ai.generation.endpoints.fixture.probed_model": "forged"}), json!([]), StatusCode::UNPROCESSABLE_ENTITY,
                Some(probe_required(&unprobed("fixture"), &fixture_path, &activate("fixture")))),
            // A dotted request key is reported as the one segment it was sent as.
            (revision, json!({"ai.generation.endpoints.plain.probed_model": "forged"}), json!([]), StatusCode::UNPROCESSABLE_ENTITY,
                Some(probe_required(&forged("probed_model", "plain"), &["values", "ai.generation.endpoints.plain.probed_model"], &activate("plain")))),
        ];
        for (expected, values, unset, status, body) in refusals {
            let response = call(&family, native_patch(expected, values.clone(), unset.clone())?).await;
            assert_eq!(response.status(), status, "values {values}, unset {unset}");
            let answer = json_body(response).await;
            if let Some(body) = body {
                assert_eq!(answer, body, "values {values}, unset {unset}");
            }
            assert_eq!(document_store(&pool).await?, before);
        }
        // Of two forged fields, the first in request order is named.
        let mut request = native_patch(revision, json!({}), json!([]))?;
        *request.body_mut() = Body::from(format!(
            r#"{{"expected_revision": {revision}, "unset": [], "values": {{"ai.generation.endpoints.plain.probed_tools": true, "ai.generation.endpoints.plain.input_modalities": ["text"]}}}}"#
        ));
        let response = call(&family, request).await;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            json_body(response).await,
            probe_required(&forged("probed_tools", "plain"), &["values", "ai.generation.endpoints.plain.probed_tools"], &activate("plain")),
        );
        assert_eq!(document_store(&pool).await?, before);

        // Unchanged evidence and an explicit default leave the evidence in place.
        for values in [
            json!({"ai.generation.endpoints.plain.probed_model": "plain-served"}),
            json!({"ai.generation.endpoints.plain.protocol": "openai-compatible"}),
        ] {
            let response = call(&family, native_patch(document_store(&pool).await?.0, values.clone(), json!([]))?).await;
            assert_eq!(response.status(), StatusCode::OK, "{values}");
            assert_eq!(stored_value(&pool, "plain.probed_model").await?.as_deref(), Some(r#""plain-served""#));
        }
        // A changed identity clears the evidence.
        let response = call(&family, native_patch(document_store(&pool).await?.0, json!({"ai.generation.endpoints.plain.model": "plain-next"}), json!([]))?).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(json_body(response).await["changed_keys"].as_array().is_some_and(|keys| keys.contains(&json!("ai.generation.endpoints.plain.probed_model"))));
        assert_eq!(stored_value(&pool, "plain.probed_model").await?.as_deref(), Some("null"));
        // Clearing evidence is not a forgery.
        let response = call(&family, native_patch(document_store(&pool).await?.0, json!({"ai.generation.endpoints.fixture.probed_tools": null, "ai.generation.endpoints.fixture.wire_api": "chat-completions"}), json!([]))?).await;
        assert_eq!(response.status(), StatusCode::OK);
        // Leaving the responses wire contract is not refused, and clears the rest of the evidence.
        for field in ["probed_model", "input_modalities", "probed_json", "probed_tools"] {
            assert_eq!(stored_value(&pool, &format!("fixture.{field}")).await?.as_deref(), Some("null"), "{field}");
        }
        assert_eq!(stored_value(&pool, "fixture.api_key").await?.as_deref(), Some(r#""$secret:fixture_endpoint""#));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn config_document_write_enforces_endpoint_probe_evidence() -> Result<()> {
    super::common::database_case(async |db| {
        let home = tempfile::tempdir()?;
        let pool = endpoint_fixture(db, home.path()).await?;
        let family = RuntimeFamily::new(Arc::clone(&pool), home.path().to_owned());
        let import = |revision, content: &str| {
            config_document_write_request(Method::POST, "/api/config/import", revision, content)
        };
        let revision = super::common::CONFIG_REVISION;
        let before = document_store(&pool).await?;
        let refusals = [
            // Evidence is checked before the responses endpoint is.
            (
                ENDPOINT_YAML.replace("probed_model: fixture-served", "probed_model: forged"),
                probe_required(
                    "Probe evidence 'probed_model' for endpoint 'fixture' is activation-owned; save it through /api/config/generation-endpoints/fixture/activate",
                    &["content", "ai", "generation", "endpoints", "fixture", "probed_model"],
                    "Re-import the exported evidence unchanged or activate endpoint 'fixture'",
                ),
            ),
            // Omitting a responses endpoint removes it, which needs the probe too.
            (
                "ai:\n  generation:\n    endpoints:\n      plain:\n        api_base: https://plain.invalid/v1\n        model: plain-model\n        probed_model: plain-served\n".to_owned(),
                probe_required(
                    "Responses endpoint 'fixture' must be probed and activated before YAML import",
                    &["content", "ai", "generation", "endpoints", "fixture", "wire_api"],
                    "Probe and activate endpoint 'fixture' before importing YAML",
                ),
            ),
        ];
        for (content, body) in refusals {
            let response = call(&family, import(revision, &content)?).await;
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY, "{content}");
            assert_eq!(json_body(response).await, body, "{content}");
            assert_eq!(document_store(&pool).await?, before);
            // Compare mode dry-runs the same guards against Python's refusal.
            let mut altered = body.clone();
            altered["error"]["message"] = json!("Wrong diagnostic");
            for (python, verdict) in [
                (body, ProxiedCheck::Verified),
                (altered, ProxiedCheck::Mismatch("/error".into())),
            ] {
                let (parts, request) = import(revision, &content)?.into_parts();
                let request = request.collect().await?.to_bytes();
                let checked = <RuntimeFamily as RouteFamily<()>>::check_proxied(
                    &family,
                    &parts,
                    &request,
                    StatusCode::UNPROCESSABLE_ENTITY,
                    &serde_json::to_vec(&python)?,
                )
                .await;
                assert_eq!(checked, verdict, "{content}");
            }
            assert_eq!(document_store(&pool).await?, before);
        }

        // The exported document, masked key included, imports without touching the endpoints.
        let response = call(&family, import(revision, ENDPOINT_YAML)?).await;
        assert_eq!(response.status(), StatusCode::OK);
        let (revision, rows) = document_store(&pool).await?;
        for (field, value) in ENDPOINT_ROWS {
            let key = format!("{ENDPOINTS}.{field}");
            assert!(
                rows.contains(&(key, value.to_owned(), super::common::CONFIG_REVISION)),
                "{field} changed"
            );
        }
        // A changed identity clears that endpoint's evidence and keeps the other's.
        let content = ENDPOINT_YAML.replace("model: plain-model", "model: plain-next");
        let response = call(&family, import(revision, &content)?).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(stored_value(&pool, "plain.probed_model").await?.as_deref(), Some("null"));
        assert_eq!(stored_value(&pool, "fixture.probed_model").await?.as_deref(), Some(r#""fixture-served""#));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn config_document_write_compare_verifies_without_writing() -> Result<()> {
    super::common::database_case(async |db| {
        let home = tempfile::tempdir()?;
        let pool = config_document_write_fixture(db, home.path()).await?;
        let family = RuntimeFamily::new(Arc::clone(&pool), home.path().to_owned());
        let client = pool.get().await?;
        let revision = super::common::CONFIG_REVISION + 1;
        client.execute("UPDATE config_state SET revision = $1", &[&revision]).await?;
        client.execute("DELETE FROM config_store WHERE key = 'logging.backup_count'", &[]).await?;
        client.execute(
            "INSERT INTO config_store (key, value, source, revision) VALUES ('logging.level', $1, 'user', $2)",
            &[&r#""debug""#, &revision],
        ).await?;
        drop(client);
        let before = document_store(&pool).await?;
        for (method, path) in [(Method::PUT, "/api/config/template"), (Method::POST, "/api/config/import")] {
            let request = config_document_write_request(method, path, revision - 1, REPLACEMENT_YAML)?;
            let (parts, body) = request.into_parts();
            let request_bytes = body.collect().await?.to_bytes();
            let response = |revision, changed_keys: &[&str]| serde_json::to_vec(&json!({
                "committed": true,
                "revision": revision,
                "changed_keys": changed_keys,
            }));
            let matched = <RuntimeFamily as RouteFamily<()>>::check_proxied(
                &family, &parts, &request_bytes, StatusCode::OK, &response(revision, &["logging.level"])?,
            ).await;
            assert_eq!(matched, ProxiedCheck::Verified, "{path}");
            let mixed = <RuntimeFamily as RouteFamily<()>>::check_proxied(
                &family, &parts, &request_bytes, StatusCode::OK,
                &response(revision, &["logging.backup_count", "logging.level"])?,
            ).await;
            assert_eq!(mixed, ProxiedCheck::Skipped, "{path}");
            let moved = <RuntimeFamily as RouteFamily<()>>::check_proxied(
                &family, &parts, &request_bytes, StatusCode::OK, &response(revision - 1, &["logging.level"])?,
            ).await;
            assert_eq!(moved, ProxiedCheck::Skipped, "{path}");
            assert_eq!(document_store(&pool).await?, before);
        }
        for (expected, content, verdict) in [
            (revision, "logging:\n  level: error\n", ProxiedCheck::Mismatch("/changed_keys".into())),
            (revision, "logging:\n  level: debug\n  backup_count: 7\n", ProxiedCheck::Mismatch("/changed_keys".into())),
            (revision, "{}\n", ProxiedCheck::Mismatch("/changed_keys".into())),
            (revision - 1, REPLACEMENT_YAML, ProxiedCheck::Mismatch("/revision".into())),
            (revision, REPLACEMENT_YAML, ProxiedCheck::Verified),
            (revision, "logging:\n  level: debug\n  backup_count: 5\n", ProxiedCheck::Verified),
        ] {
            let request = config_document_write_request(Method::PUT, "/api/config/template", expected, content)?;
            let (parts, body) = request.into_parts();
            let request_bytes = body.collect().await?.to_bytes();
            let response = serde_json::to_vec(&json!({"committed": true, "revision": revision, "changed_keys": []}))?;
            let checked = <RuntimeFamily as RouteFamily<()>>::check_proxied(
                &family, &parts, &request_bytes, StatusCode::OK, &response,
            ).await;
            assert_eq!(checked, verdict, "{content}");
            assert_eq!(document_store(&pool).await?, before);
        }

        pool.get().await?.execute(
            "INSERT INTO config_store (key, value, source, revision) VALUES ('voice.openai_compatible_audio', $1, 'user', $2)",
            &[&r#"[{"provider":"fixture","url":"https://example.invalid","model":"fixture","api_key":"$secret:fixture"}]"#, &revision],
        ).await?;
        let before = document_store(&pool).await?;
        for (url, verdict) in [
            ("https://example.invalid", ProxiedCheck::Verified),
            ("https://wrong.invalid", ProxiedCheck::Mismatch("/changed_keys".into())),
        ] {
            let content = format!(
                "{REPLACEMENT_YAML}voice:\n  openai_compatible_audio:\n    - provider: fixture\n      url: {url}\n      model: fixture\n      api_key: '********'\n",
            );
            let request = config_document_write_request(Method::POST, "/api/config/import", revision, &content)?;
            let (parts, body) = request.into_parts();
            let request_bytes = body.collect().await?.to_bytes();
            let response = serde_json::to_vec(&json!({"committed": true, "revision": revision, "changed_keys": []}))?;
            let checked = <RuntimeFamily as RouteFamily<()>>::check_proxied(
                &family, &parts, &request_bytes, StatusCode::OK, &response,
            ).await;
            assert_eq!(checked, verdict);
            assert_eq!(document_store(&pool).await?, before);
        }

        let max_revision = (1_i64 << 53) - 1;
        pool.get().await?.execute("UPDATE config_state SET revision = $1", &[&max_revision]).await?;
        let before = document_store(&pool).await?;
        let request = config_document_write_request(
            Method::POST, "/api/config/import", max_revision, "logging:\n  level: error\n",
        )?;
        let (parts, body) = request.into_parts();
        let request_bytes = body.collect().await?.to_bytes();
        let response = serde_json::to_vec(&json!({"error": {
            "code": "revision_exhausted",
            "message": "Configuration revision cannot be advanced",
            "path": ["expected_revision"],
            "retryable": false,
        }}))?;
        let checked = <RuntimeFamily as RouteFamily<()>>::check_proxied(
            &family, &parts, &request_bytes, StatusCode::UNPROCESSABLE_ENTITY, &response,
        ).await;
        assert_eq!(checked, ProxiedCheck::Skipped);
        assert_eq!(document_store(&pool).await?, before);
        Ok(())
    }).await
}

#[test]
fn config_patch_compare_claims_only_operators_without_native_marker() -> Result<()> {
    let home = tempfile::tempdir()?;
    let family = RuntimeFamily::new(unreachable_pool()?, home.path().to_owned());
    let path = "/api/config/values";
    let mut operator = parts(Method::PATCH, path, Some(caller_of(CallerClass::ApiKey)));
    operator.extensions.remove::<NativeConfigPatch>();
    assert!(
        claims(&family, &operator),
        "Compare must claim the admitted operator's PATCH"
    );

    let mut agent = parts(Method::PATCH, path, Some(caller_of(CallerClass::Agent)));
    agent.extensions.remove::<NativeConfigPatch>();
    assert!(!claims(&family, &agent));
    agent.extensions.insert(NativeConfigPatch);
    assert!(claims(&family, &agent));

    let mut unadmitted = parts(Method::PATCH, path, None);
    unadmitted.extensions.remove::<NativeConfigPatch>();
    unadmitted
        .headers
        .insert("x-gobby-key-id", "unverified".parse()?);
    assert!(!claims(&family, &unadmitted));
    Ok(())
}

#[tokio::test]
async fn config_patch_compare_verifies_public_values_without_writing() -> Result<()> {
    super::common::database_case(async |db| {
        let home = tempfile::tempdir()?;
        let pool = config_document_write_fixture(db, home.path()).await?;
        let family = RuntimeFamily::new(Arc::clone(&pool), home.path().to_owned());
        let revision = super::common::CONFIG_REVISION + 1;
        let client = pool.get().await?;
        client.execute("UPDATE config_state SET revision = $1", &[&revision]).await?;
        client.execute(
            "INSERT INTO config_store (key, value, source, revision) VALUES ('logging.level', $1, 'user', $2)",
            &[&r#""debug""#, &revision],
        ).await?;
        drop(client);
        let before = document_store(&pool).await?;
        let mut parts = parts(Method::PATCH, "/api/config/values", Some(caller_of(CallerClass::ApiKey)));
        parts.extensions.remove::<NativeConfigPatch>();
        parts.headers.insert(CONTENT_TYPE, "application/json".parse()?);
        for (expected, values, unset, reported, changed, verdict) in [
            (revision - 1, json!({"logging": {"level": "debug"}}), json!([]), revision, json!(["logging.level"]), ProxiedCheck::Verified),
            (revision, json!({"logging": {"level": "error"}}), json!([]), revision, json!([]), ProxiedCheck::Mismatch("/changed_keys".into())),
            (revision, json!({}), json!(["logging.backup_count"]), revision, json!([]), ProxiedCheck::Mismatch("/changed_keys".into())),
            (revision - 1, json!({}), json!([]), revision, json!(["logging.level"]), ProxiedCheck::Mismatch("/changed_keys".into())),
            (revision - 1, json!({"logging.level": "debug"}), json!([]), revision, json!([]), ProxiedCheck::Mismatch("/revision".into())),
            (revision - 2, json!({"logging.level": "debug"}), json!([]), revision - 1, json!(["logging.level"]), ProxiedCheck::Skipped),
            (revision - 1, json!({"logging.level": "debug"}), json!(["logging.max_size_mb"]), revision, json!(["logging.level", "logging.max_size_mb"]), ProxiedCheck::Skipped),
            (revision, json!({"logging.level": "debug"}), json!([]), revision, json!([]), ProxiedCheck::Verified),
        ] {
            let body = serde_json::to_vec(&json!({"expected_revision": expected, "values": values, "unset": unset}))?;
            let response = serde_json::to_vec(&json!({"committed": true, "revision": reported, "changed_keys": changed}))?;
            let actual = <RuntimeFamily as RouteFamily<()>>::check_proxied(
                &family, &parts, &body, StatusCode::OK, &response,
            ).await;
            assert_eq!(actual, verdict, "values {values}, unset {unset}, keys {changed}, revision {reported}");
            assert_eq!(document_store(&pool).await?, before);
        }
        Ok(())
    }).await
}

#[tokio::test]
async fn config_patch_compare_verifies_validation_refusal_without_writing() -> Result<()> {
    super::common::database_case(async |db| {
        let home = tempfile::tempdir()?;
        let pool = config_document_write_fixture(db, home.path()).await?;
        let family = RuntimeFamily::new(Arc::clone(&pool), home.path().to_owned());
        let before = document_store(&pool).await?;
        let mut parts = parts(
            Method::PATCH,
            "/api/config/values",
            Some(caller_of(CallerClass::ApiKey)),
        );
        parts.extensions.remove::<NativeConfigPatch>();
        parts
            .headers
            .insert(CONTENT_TYPE, "application/json".parse()?);
        let request = serde_json::to_vec(&json!({
            "expected_revision": before.0,
            "values": {"logging": {"missing_fixture_key": 1}},
        }))?;
        for (message, verdict) in [
            ("Unknown configuration key", ProxiedCheck::Verified),
            (
                "Wrong diagnostic",
                ProxiedCheck::Mismatch("/error/message".into()),
            ),
        ] {
            let response = serde_json::to_vec(&json!({"error": {
                "code": "validation_error", "message": message,
                "path": ["values", "logging", "missing_fixture_key"], "retryable": false,
            }}))?;
            let actual = <RuntimeFamily as RouteFamily<()>>::check_proxied(
                &family,
                &parts,
                &request,
                StatusCode::UNPROCESSABLE_ENTITY,
                &response,
            )
            .await;
            assert_eq!(actual, verdict);
            assert_eq!(document_store(&pool).await?, before);
        }
        let request = serde_json::to_vec(&json!({
            "expected_revision": before.0,
            "values": {"logging.backup_count": 8},
            "unset": ["logging.backup_count"],
        }))?;
        let response = serde_json::to_vec(&json!({"error": {
            "code": "validation_error",
            "message": "Configuration patch operations overlap: ['logging.backup_count']",
            "path": ["values"], "retryable": false,
        }}))?;
        let actual = <RuntimeFamily as RouteFamily<()>>::check_proxied(
            &family,
            &parts,
            &request,
            StatusCode::UNPROCESSABLE_ENTITY,
            &response,
        )
        .await;
        assert_eq!(actual, ProxiedCheck::Verified);
        assert_eq!(document_store(&pool).await?, before);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn unresolved_values_are_omitted() -> Result<()> {
    database_case(async |db| {
        let home = tempfile::tempdir()?;
        let active_values = json!({
            "databases.qdrant.url": "${GOBBY_RUNTIME_TEST_UNSET}",
            "databases.falkordb.host": "$secret:falkordb_host",
            "databases.falkordb.port": "${GOBBY_RUNTIME_TEST_UNSET:-$secret:falkordb_port}",
            "ai.embeddings.routing": "${not-a-variable}",
            "ai.embeddings.model": "prefix-${GOBBY_RUNTIME_TEST_UNSET:-}",
            "ai.embeddings.query_prefix": "literal ${ never closed",
        });
        db.publish(&deployment_token(home.path()), 2, &document(active_values))
            .await?;
        let family = RuntimeFamily::new(pool(&db.url)?, home.path().to_owned());

        let response = call(&family, effective()).await;

        assert_eq!(response.status(), StatusCode::OK);
        // An empty default resolves; an unclosed `${` is no reference at all.
        assert_eq!(
            json_body(response).await,
            json!({
                "revision": 2,
                "config": {
                    "ai.embeddings.model": "prefix-",
                    "ai.embeddings.query_prefix": "literal ${ never closed",
                },
            })
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn missing_row_is_unavailable_and_database_failure_fails() -> Result<()> {
    database_case(async |db| {
        let home = tempfile::tempdir()?;
        let other = tempfile::tempdir()?;
        let state = document(json!({"ai.embeddings.model": "another deployment"}));
        db.publish(&deployment_token(other.path()), 3, &state)
            .await?;

        let missing = call(
            &RuntimeFamily::new(pool(&db.url)?, home.path().to_owned()),
            effective(),
        )
        .await;

        assert_eq!(missing.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(missing.headers()[CONTENT_TYPE], "application/json");
        assert_eq!(missing.headers().get(CACHE_CONTROL), None);
        assert_eq!(
            json_body(missing).await,
            json!({
                "error": {
                    "code": "runtime_unavailable",
                    "message": "Configuration runtime is still starting",
                    "path": [],
                    "retryable": true,
                },
            })
        );

        let failed = call(
            &RuntimeFamily::new(unreachable_pool()?, home.path().to_owned()),
            effective(),
        )
        .await;

        assert_eq!(failed.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(failed.headers()[CONTENT_TYPE], "application/json");
        assert_eq!(failed.headers().get(CACHE_CONTROL), None);
        assert_eq!(
            json_body(failed).await,
            json!({"detail": "Internal server error"})
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn claims_follow_the_route_table() -> Result<()> {
    let home = tempfile::tempdir()?;
    let family = RuntimeFamily::new(unreachable_pool()?, home.path().to_owned());

    assert!(
        NATIVE_ROUTES
            .iter()
            .any(|row| row.method == Method::GET && row.path == "/api/config/schema"),
        "the public schema route must be in the native table"
    );

    for row in NATIVE_ROUTES {
        let path = concrete(row.path);
        let method = &row.method;
        assert!(
            !claims(&family, &parts(method.clone(), &path, None)),
            "{method} {path} without a caller"
        );
        for caller in admitted_callers() {
            let class = caller.class();
            assert_eq!(
                claims(&family, &parts(method.clone(), &path, Some(caller))),
                row.callers.contains(&class),
                "{method} {path} for {class:?}"
            );
        }
        // The router registers every row.
        let served = call(
            &family,
            request(method.clone(), &path, Some(caller_of(row.callers[0]))),
        )
        .await;
        assert!(
            !matches!(
                served.status(),
                StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
            ),
            "{method} {path} answered {}",
            served.status()
        );
    }

    for (method, path) in [
        (Method::DELETE, "/api/runtime/config"),
        (Method::GET, "/api/config/no-such-route"),
    ] {
        for caller in admitted_callers() {
            let class = caller.class();
            assert!(
                !claims(&family, &parts(method.clone(), path, Some(caller))),
                "{method} {path} for {class:?}"
            );
        }
        // Nothing outside the table is registered.
        let unserved = call(
            &family,
            request(method.clone(), path, Some(caller_of(CallerClass::ApiKey))),
        )
        .await;
        assert!(
            matches!(
                unserved.status(),
                StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
            ),
            "{method} {path} answered {}",
            unserved.status()
        );
    }
    Ok(())
}

/// One admitted caller of every class the front door's admission names.
fn admitted_callers() -> Vec<admission::Caller> {
    let api_key = admission::Caller::ApiKey {
        user_id: "user-1".into(),
        machine_id: "machine-1".into(),
        key_id: "key-1".into(),
    };
    let claims = admission::AgentClaims {
        kind: "session".into(),
        session_id: "session-1".into(),
        project_id: "project-a".into(),
        machine_id: "machine-1".into(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 1_700_000_000,
        exp: 1_700_003_600,
    };
    vec![
        api_key.clone(),
        admission::Caller::BreakGlass,
        admission::Caller::Browser {
            user_id: "user-1".into(),
        },
        admission::Caller::BrowserConfined(admission::Confinement {
            user_id: "user-1".into(),
            project_id: "project-a".into(),
            session_id: Some("session-1".into()),
            run_id: None,
            expires_at: 1_800_000_000,
        }),
        admission::Caller::Agent(claims.clone()),
        admission::Caller::AgentRenewal(claims),
        admission::Caller::Internal {
            family: "probe",
            on_behalf: Some(Box::new(api_key)),
        },
        admission::Caller::daemon_owned(None, None, Some("pe-1".into())),
    ]
}

/// `method path` as the front door hands it to the family: with the grant a gated row
/// needs, the key-id header only when `key_header`, and `admitted` attached.
fn admitted_parts(
    row: &gobby_runtime::NativeRoute,
    key_header: bool,
    admitted: Option<Admission>,
) -> Parts {
    let mut presented = parts(row.method.clone(), &concrete(row.path), None);
    if key_header {
        presented
            .headers
            .insert("x-gobby-key-id", "key-1".parse().expect("header"));
    }
    if let Some(admitted) = admitted {
        presented.extensions.insert(admitted);
    }
    presented
}

#[tokio::test]
async fn claims_read_the_admitted_caller_class_not_the_key_header() -> Result<()> {
    let home = tempfile::tempdir()?;
    let family = RuntimeFamily::new(unreachable_pool()?, home.path().to_owned());
    let agent = admitted_callers()
        .into_iter()
        .find(|caller| caller.class() == CallerClass::Agent)
        .expect("an agent caller");

    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for row in NATIVE_ROUTES {
        let route = format!("{} {}", row.method, row.path);
        // Written out here, so a widened manifest row fails this test.
        let callers: &[CallerClass] = match row.path {
            "/api/config/values" if row.method == Method::PATCH => &[
                CallerClass::ApiKey,
                CallerClass::BreakGlass,
                CallerClass::Browser,
                CallerClass::Agent,
            ],
            // R23: confined browsers join with their project selector (row 14).
            "/api/config/schema"
            | "/api/config/values"
            | "/api/config/ui-settings"
            | "/api/config/tool-approvals/global" => &[
                CallerClass::ApiKey,
                CallerClass::BreakGlass,
                CallerClass::Browser,
            ],
            "/api/config/effective" => &[CallerClass::ApiKey],
            "/api/runtime/config" => &[CallerClass::ApiKey, CallerClass::Agent],
            "/api/runtime/handshake" => &[
                CallerClass::ApiKey,
                CallerClass::Agent,
                CallerClass::AgentRenewal,
            ],
            // The document, prompt, secret and preview rows serve the operator: an API key or an
            // unconfined browser. Confined browsers and agents are refused.
            "/api/config/template"
            | "/api/config/export"
            | "/api/config/import"
            | "/api/config/prompts"
            | "/api/config/prompts/{*path}"
            | "/api/config/secrets"
            | "/api/config/secrets/{name}"
            | "/api/config/validation-detection/preview"
            | "/api/config/generation-endpoints/{endpoint_name}/activate" => {
                &[CallerClass::ApiKey, CallerClass::Browser]
            }
            path => panic!("no caller classes pinned for {path}"),
        };
        for caller in admitted_callers() {
            let class = caller.class();
            let presented = admitted_parts(row, false, Some(Admission::Admitted(caller)));
            actual.push((format!("{route} {class:?}"), claims(&family, &presented)));
            expected.push((format!("{route} {class:?}"), callers.contains(&class)));
        }
        // The grant routes claim a refused admission, so the door answers it (R25).
        let refusals = ["/api/runtime/config", "/api/runtime/handshake"].contains(&row.path);
        let unadmitted = [
            (
                "unauthenticated",
                false,
                Some(Admission::Unauthenticated),
                false,
            ),
            (
                "rejected",
                false,
                Some(Admission::Rejected(admission::Refusal::new(
                    StatusCode::UNAUTHORIZED,
                    Some("missing_auth"),
                ))),
                refusals,
            ),
            (
                "expired capability",
                false,
                Some(Admission::Rejected(admission::Refusal::new(
                    StatusCode::UNAUTHORIZED,
                    Some("capability_expired"),
                ))),
                refusals,
            ),
            ("key header, no admission", true, None, false),
            (
                "key header, an agent admitted",
                true,
                Some(Admission::Admitted(agent.clone())),
                callers.contains(&CallerClass::Agent),
            ),
        ];
        for (label, key_header, admitted, claimed) in unadmitted {
            let presented = admitted_parts(row, key_header, admitted);
            actual.push((format!("{route} {label}"), claims(&family, &presented)));
            expected.push((format!("{route} {label}"), claimed));
        }
    }

    assert_eq!(actual, expected);
    Ok(())
}

#[tokio::test]
async fn proxied_handshake_check_reads_the_admitted_caller_class_not_the_key_header() -> Result<()>
{
    let home = tempfile::tempdir()?;
    let family = RuntimeFamily::new(unreachable_pool()?, home.path().to_owned());
    let handshake = NATIVE_ROUTES
        .iter()
        .find(|row| row.path == "/api/runtime/handshake")
        .expect("the handshake row");
    let agent = admitted_callers()
        .into_iter()
        .find(|caller| caller.class() == CallerClass::Agent)
        .expect("an agent caller");
    let api_key = admitted_callers()
        .into_iter()
        .find(|caller| caller.class() == CallerClass::ApiKey)
        .expect("an api key caller");
    let rows = [
        ("key header, no admission", true, None),
        (
            "key header, an agent admitted",
            true,
            Some(Admission::Admitted(agent)),
        ),
        (
            "key header, unauthenticated",
            true,
            Some(Admission::Unauthenticated),
        ),
        (
            "an api key admitted, no key header",
            false,
            Some(Admission::Admitted(api_key)),
        ),
    ];

    let mut actual = Vec::new();
    for (label, key_header, admitted) in rows {
        let presented = admitted_parts(handshake, key_header, admitted);
        let checked = <RuntimeFamily as RouteFamily<()>>::check_proxied(
            &family,
            &presented,
            b"{}",
            StatusCode::OK,
            b"{}",
        )
        .await;
        actual.push((label, checked));
    }

    // Only an admitted caller is checked. The API key's check fails at the first
    // published-state read of the unreachable hub; the agent's body is one the handshake
    // refuses, so a 200 is wrong before any read.
    assert_eq!(
        actual,
        vec![
            ("key header, no admission", ProxiedCheck::Skipped),
            (
                "key header, an agent admitted",
                ProxiedCheck::Mismatch("/status".into())
            ),
            ("key header, unauthenticated", ProxiedCheck::Skipped),
            (
                "an api key admitted, no key header",
                ProxiedCheck::Mismatch("/grant/config_revision".into()),
            ),
        ]
    );
    Ok(())
}

/// `GET /api/runtime/config` in Python's order (runtime_config.py:22-49, R14), for managed grants.
#[cfg(unix)]
mod runtime_config {
    use anyhow::{Result, ensure};
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use gobby_core::admission::{Admission, Caller};
    use gobby_core::grant::presentation::sign_grant;
    use gobby_core::grant::{
        GRANT_HEADER, GrantBundle, PrincipalKind, deployment_token, encode_grant_header,
    };
    use gobby_runtime::RuntimeFamily;
    use serde_json::{Value, json};

    use super::super::common::{
        CONFIG_REVISION, SECRET, TestDb, api_key_admission, claims, database_case,
    };
    use super::super::handshake_managed::{
        Seat, agent_request, answered, claimed_body, granted, manager, run_claims, seat,
    };

    const MANAGED: [PrincipalKind; 3] = [
        PrincipalKind::AgentRun,
        PrincipalKind::ToolChat,
        PrincipalKind::Maintenance,
    ];

    /// The grant a live agent run is issued by its own handshake.
    async fn managed_grant(seat: &Seat) -> Result<GrantBundle> {
        let claims = run_claims(seat, 3_600);
        let answer = answered(&seat.family, agent_request(&claims, &claimed_body(&claims))).await;
        granted(seat, &answer)
    }

    /// `grant` changed by `change` and signed again, as the daemon would have issued it.
    fn reissued(grant: &GrantBundle, change: impl FnOnce(&mut GrantBundle)) -> Result<GrantBundle> {
        let mut grant = grant.clone();
        change(&mut grant);
        Ok(sign_grant(&grant, SECRET.as_bytes())?)
    }

    fn config_request(admission: Admission, header: Option<&[u8]>) -> Result<Request<Body>> {
        let builder = Request::builder()
            .method(Method::GET)
            .uri("/api/runtime/config")
            .extension(admission);
        let builder = match header {
            Some(value) => builder.header(GRANT_HEADER, value),
            None => builder,
        };
        Ok(builder.body(Body::empty())?)
    }

    async fn answer(
        family: &RuntimeFamily,
        admission: Admission,
        header: Option<&[u8]>,
    ) -> Result<(StatusCode, Option<String>, Value)> {
        Ok(answered(family, config_request(admission, header)?).await)
    }

    fn agent(seat: &Seat) -> Admission {
        Admission::Admitted(Caller::Agent(run_claims(seat, 3_600)))
    }

    async fn presented(seat: &Seat, grant: &GrantBundle) -> Result<(StatusCode, Value)> {
        let header = encode_grant_header(grant)?;
        let (status, _, body) = answer(&seat.family, agent(seat), Some(header.as_bytes())).await?;
        Ok((status, body))
    }

    async fn revoke(db: &TestDb, seat: &Seat) -> Result<()> {
        let outcome = manager(db, seat)?
            .revoke(seat.run, Some(1), "run_finished")
            .await?;
        ensure!(outcome.completed, "the fixture revocation completed");
        Ok(())
    }

    fn revoked_body() -> Value {
        json!({"code": "revoked", "error": "revoked", "message": "grant has been revoked"})
    }

    /// The route compares no bearer with the grant, so the run and an operator present it alike.
    #[tokio::test]
    async fn managed_grant_presents() -> Result<()> {
        database_case(async |db| {
            let seat = seat(db).await?;
            let grant = managed_grant(&seat).await?;
            let header = encode_grant_header(&grant)?;
            for admission in [agent(&seat), api_key_admission()] {
                let (parts, _) =
                    config_request(admission.clone(), Some(header.as_bytes()))?.into_parts();
                assert!(claims(&seat.family, &parts), "{admission:?} is forwarded");
                let (status, cache, body) =
                    answer(&seat.family, admission, Some(header.as_bytes())).await?;
                assert_eq!(status, StatusCode::OK, "{body}");
                assert_eq!(cache.as_deref(), Some("no-store"));
                assert_eq!(body["config_revision"], CONFIG_REVISION);
                assert!(body["settings"].is_object(), "{body}");
            }
            for kind in MANAGED {
                let grant = reissued(&grant, |grant| grant.principal.kind = kind)?;
                let (status, body) = presented(&seat, &grant).await?;
                assert_eq!(status, StatusCode::OK, "{kind:?}: {body}");
            }
            Ok(())
        })
        .await
    }

    /// `_grant_principal_revoked` (runner_init/servers.py:577-595) for the managed kinds.
    #[tokio::test]
    async fn managed_revoked_rejected() -> Result<()> {
        database_case(async |db| {
            let seat = seat(db).await?;
            let grant = managed_grant(&seat).await?;
            revoke(db, &seat).await?;
            for kind in MANAGED {
                let named = reissued(&grant, |grant| grant.principal.kind = kind)?;
                assert_eq!(
                    presented(&seat, &named).await?,
                    (StatusCode::FORBIDDEN, revoked_body()),
                    "{kind:?}"
                );
                // Python skips the lookup for a principal with no execution.
                for execution in [None, Some(String::new())] {
                    let unnamed = reissued(&named, |grant| {
                        grant.principal.execution_id.clone_from(&execution);
                    })?;
                    let (status, body) = presented(&seat, &unnamed).await?;
                    assert_eq!(status, StatusCode::OK, "{kind:?} {execution:?}: {body}");
                }
                // `UUID(execution_id)` raises ValueError.
                let unparsable = reissued(&named, |grant| {
                    grant.principal.execution_id = Some("not-a-uuid".into());
                })?;
                assert_eq!(
                    presented(&seat, &unparsable).await?,
                    (
                        StatusCode::BAD_REQUEST,
                        json!({"detail": "malformed grant"})
                    ),
                    "{kind:?}"
                );
            }
            Ok(())
        })
        .await
    }

    /// The header is required first, the grant service next, and only then is it decoded.
    #[tokio::test]
    async fn malformed_with_missing_service_503() -> Result<()> {
        database_case(async |db| {
            let seat = seat(db).await?;
            let required = (
                StatusCode::UNAUTHORIZED,
                json!({"detail": "Runtime grant required"}),
            );
            let malformed = (
                StatusCode::BAD_REQUEST,
                json!({"detail": "malformed grant"}),
            );
            let unavailable = (
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"detail": "grant service unavailable"}),
            );
            // Not base64url, and a byte that is not ASCII.
            let undecodable: [&[u8]; 2] = [b"%%%not-base64url%%%", b"\xff"];
            let without_service = RuntimeFamily::without_service(seat.home.path().to_owned());

            for header in [None, Some(&b""[..])] {
                for family in [&seat.family, &without_service] {
                    let (status, _, body) = answer(family, agent(&seat), header).await?;
                    assert_eq!((status, body), required, "{header:?}");
                }
            }
            for header in undecodable {
                let (status, _, body) = answer(&seat.family, agent(&seat), Some(header)).await?;
                assert_eq!((status, body), malformed, "{header:?}");
            }
            db.unseed_deployment(&deployment_token(seat.home.path()))
                .await?;
            for header in undecodable {
                for family in [&seat.family, &without_service] {
                    let (status, _, body) = answer(family, agent(&seat), Some(header)).await?;
                    assert_eq!((status, body), unavailable, "{header:?}");
                }
            }
            Ok(())
        })
        .await
    }

    /// The config runtime is read last: a revoked grant is refused without one.
    #[tokio::test]
    async fn missing_runtime_503() -> Result<()> {
        database_case(async |db| {
            let seat = seat(db).await?;
            let grant = managed_grant(&seat).await?;
            db.unpublish(&deployment_token(seat.home.path())).await?;
            assert_eq!(
                presented(&seat, &grant).await?,
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"detail": "runtime configuration unavailable"}),
                )
            );
            revoke(db, &seat).await?;
            assert_eq!(
                presented(&seat, &grant).await?,
                (StatusCode::FORBIDDEN, revoked_body())
            );
            Ok(())
        })
        .await
    }

    /// A pool outage reaches Python's app handler, which answers 503 (exception_handlers.py:74-134).
    #[tokio::test]
    async fn hub_outage_answers_hub_503() -> Result<()> {
        let home = tempfile::tempdir()?;
        let family = RuntimeFamily::new(super::unreachable_pool()?, home.path().to_owned());
        let (status, _, body) = answer(&family, api_key_admission(), Some(b"e30")).await?;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            body,
            json!({"status": "error", "message": "Hub temporarily unavailable"})
        );
        Ok(())
    }
}

/// R7 (#27038 5341): the native config PATCH accepts `runtime_grant_lifetime_seconds` within
/// 1..=86400 and refuses each bound with its pydantic message, never as an unknown key. 900.5
/// and "900" are refused as non-integers (a GREEN 5342 row, 23402 (2)).
#[tokio::test]
async fn grant_lifetime_patch_is_bounded() -> Result<()> {
    super::common::database_case(async |db| {
        let home = tempfile::tempdir()?;
        let pool = config_document_write_fixture(db, home.path()).await?;
        let family = RuntimeFamily::new(Arc::clone(&pool), home.path().to_owned());
        let key = "runtime_grant_lifetime_seconds";

        let revision = document_store(&pool).await?.0;
        let response = call(
            &family,
            native_patch(
                revision,
                json!({"runtime_grant_lifetime_seconds": 900}),
                json!([]),
            )?,
        )
        .await;
        let status = response.status();
        let answer = json_body(response).await;
        assert_eq!(status, StatusCode::OK, "900 is accepted: {answer}");
        let stored: Option<String> = pool
            .get()
            .await?
            .query_opt("SELECT value FROM config_store WHERE key = $1", &[&key])
            .await?
            .map(|row| row.get(0));
        assert_eq!(stored.as_deref(), Some("900"));

        // The bounds are the whole candidate's check; a non-integer, a JSON string of digits
        // included, is refused by the key's own strict integer schema first.
        for (value, bound) in [
            (json!(0), "Input should be greater than or equal to 1"),
            (json!(86_401), "Input should be less than or equal to 86400"),
            (json!(900.5), "Input should be a valid integer"),
            (json!("900"), "Input should be a valid integer"),
        ] {
            let before = document_store(&pool).await?;
            let response = call(
                &family,
                native_patch(
                    before.0,
                    json!({"runtime_grant_lifetime_seconds": value}),
                    json!([]),
                )?,
            )
            .await;
            let status = response.status();
            let answer = json_body(response).await;
            let error = &answer["error"];
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{value}: {answer}"
            );
            assert_eq!(error["code"], "validation_error", "{value}: {answer}");
            let message = error["message"].as_str().unwrap_or_default();
            assert!(message.contains(bound), "{value}: {answer}");
            assert!(
                message.contains(key) || error["path"].to_string().contains(key),
                "{value}: the refusal names the key: {answer}"
            );
            assert_eq!(
                document_store(&pool).await?,
                before,
                "{value} wrote nothing"
            );
        }
        Ok(())
    })
    .await
}
