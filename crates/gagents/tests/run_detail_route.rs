use std::{sync::Arc, time::Duration};

use axum::{
    body::{Body, to_bytes},
    http::{Method, Request, header::CONTENT_TYPE},
};
use gobby_agents::AgentsFamily;
use gobby_core::{
    admission::{Admission, Caller},
    family::{ConfigEpoch, ContextParts, FamilyContext, config_channel},
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    route_family::RouteFamily,
    schema::{SchemaRunner, schema_identity},
};
use gobby_test_support::{
    database::start_migrated_run_database,
    hub_guard::{check_test_hub, database_url_for_tests},
};
use serde_json::Value;

type TestError = Box<dyn std::error::Error + Send + Sync>;

#[tokio::test]
async fn run_detail_matches_python() -> Result<(), TestError> {
    replay(
        include_str!("../../../tests/contracts/v3/seeds/agents_http_run_detail.sql"),
        [
            serde_json::from_str(include_str!(
                "../../../tests/contracts/v3/agents_http_run_detail.json"
            ))?,
            serde_json::from_str(include_str!(
                "../../../tests/contracts/v3/agents_http_run_detail_unknown.json"
            ))?,
        ],
    )
    .await
}

#[tokio::test]
async fn run_name_matches_python() -> Result<(), TestError> {
    replay(
        include_str!("../../../tests/contracts/v3/seeds/agents_http_run_name.sql"),
        [
            serde_json::from_str(include_str!(
                "../../../tests/contracts/v3/agents_http_run_name.json"
            ))?,
            serde_json::from_str(include_str!(
                "../../../tests/contracts/v3/agents_http_run_name_unknown.json"
            ))?,
        ],
    )
    .await
}

#[tokio::test]
async fn malformed_and_missing_run_references_match_python() -> Result<(), TestError> {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/agent_run_http_errors.json"
    ))?;
    replay(
        "",
        fixture["cases"]
            .as_array()
            .expect("recorded HTTP cases")
            .iter()
            .cloned(),
    )
    .await
}

async fn replay(
    seed: &'static str,
    recordings: impl IntoIterator<Item = Value>,
) -> Result<(), TestError> {
    let (database, pool) = tokio::task::spawn_blocking(move || {
        let url = database_url_for_tests()?;
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
        let identity = schema_identity();
        let database = start_migrated_run_database(
            &guard, identity.runner_protocol_version, &identity.root_hash, |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )?;
        let mut client = connect_readwrite_without_grant(database.url())?;
        client.batch_execute(
            "INSERT INTO users (id, email, name, password_hash)
               VALUES ('21000000-0000-4000-8000-000000000001', 'run-detail@example.invalid', 'Fixture', 'fixture');
             INSERT INTO machines (id, owner_user_id)
               VALUES ('21000000-0000-4000-8000-000000000002', '21000000-0000-4000-8000-000000000001');
             INSERT INTO projects (id, name) VALUES
               ('e6490edc-0f32-5fba-b9fe-21e995efdf30', 'detail-fixture'),
               ('348b434d-2625-53d9-8ba7-eae37b188c07', 'name-fixture');",
        )?;
        client.batch_execute(seed)?;
        let pool = Pool::build(database.url(), PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-agents-run-detail-test".into(),
            acquire_timeout: Duration::from_secs(5),
        })?;
        Ok::<_, TestError>((database, pool))
    }).await??;

    let home = tempfile::tempdir()?;
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let context = FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::new(pool)),
        config,
        home: home.path().to_path_buf(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions: Default::default(),
    });
    let family = AgentsFamily::new();
    <AgentsFamily as RouteFamily<()>>::start(&family, &context)
        .await
        .map_err(|error| format!("start agent route family: {error:?}"))?;

    for recording in recordings {
        let path = recording["request"]["path"]
            .as_str()
            .expect("recorded path");
        let mut request = Request::builder()
            .method(Method::GET)
            .uri(path)
            .body(Body::empty())?;
        request
            .extensions_mut()
            .insert(Admission::Admitted(Caller::BreakGlass));
        assert!(
            <AgentsFamily as RouteFamily<()>>::route_claims(&family)
                .iter()
                .any(|claim| claim.matches(&Method::GET, path, false)),
            "native family must claim {path}"
        );
        let response = <AgentsFamily as RouteFamily<()>>::serve_claim(
            &family,
            &(),
            ([127, 0, 0, 1], 4100).into(),
            request,
        )
        .await
        .expect_err("the native family answers the claimed request");
        assert_eq!(recording["response"]["status"], response.status().as_u16());
        let content_type = recording["response"]["content_type"].as_str();
        if let Some(expected) = content_type {
            assert_eq!(response.headers()[CONTENT_TYPE], expected, "{path}");
        }
        let body = to_bytes(response.into_body(), usize::MAX).await?;
        let actual = if content_type.is_some_and(|kind| kind.starts_with("text/plain")) {
            Value::String(String::from_utf8(body.to_vec())?)
        } else {
            serde_json::from_slice(&body)?
        };
        assert_eq!(actual, recording["response"]["body"], "{path}");
    }
    drop(family);
    drop(context);
    database.teardown()?;
    Ok(())
}
