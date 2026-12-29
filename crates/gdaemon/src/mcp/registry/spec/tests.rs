use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::project::GLOBAL_PROJECT_ID;
use gobby_runtime::secrets::SecretStore;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{SpecError, build_spec};
use crate::mcp::registry::ServerRow;
use crate::mcp::registry::tests::registry_database;
use crate::mcp_client::Transport;

const PROJECT: Uuid = Uuid::from_u128(401);
const BARE_PROJECT: Uuid = Uuid::from_u128(402);
const SECRET_VALUE: &str = "fixture-sensitive-value";

/// A malformed-field case: the field the refusal must name, and the change that breaks it.
type FieldCase = (&'static str, fn(&mut ServerRow));

fn global() -> Uuid {
    GLOBAL_PROJECT_ID
        .parse()
        .expect("global project id is a UUID")
}

fn row(transport: &str) -> ServerRow {
    ServerRow {
        id: Uuid::from_u128(4_001),
        project_id: PROJECT,
        name: "fixture-server".into(),
        transport: transport.into(),
        url: (transport != "stdio").then(|| "https://fixture.invalid/mcp".into()),
        command: (transport == "stdio").then(|| "fixture-command".into()),
        args: None,
        env: None,
        headers: None,
        enabled: true,
        description: None,
        requires_oauth: false,
        oauth_provider: None,
        connect_timeout: Some(5.0),
        template_id: None,
        template_values: None,
        runtime_hook: None,
    }
}

/// A pool that never connects; a build that reads nothing from storage succeeds with it.
fn offline() -> (Arc<Pool>, SecretStore) {
    let pool = Arc::new(
        Pool::build(
            "postgresql://test@127.0.0.1:1/test",
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-mcp-spec-offline".into(),
                acquire_timeout: Duration::from_millis(200),
            },
        )
        .expect("build the offline pool"),
    );
    let secrets = SecretStore::new(pool.clone(), PathBuf::from("/nonexistent-gobby-home"));
    (pool, secrets)
}

async fn offline_build(row: &ServerRow) -> Result<crate::mcp_client::ServerSpec, SpecError> {
    let (pool, secrets) = offline();
    build_spec(&pool, &secrets, row).await
}

fn refusal(result: Result<crate::mcp_client::ServerSpec, SpecError>, context: &str) -> SpecError {
    match result {
        Err(error) => error,
        Ok(spec) => panic!("{context}: expected a refusal, built {spec:?}"),
    }
}

fn assert_invalid(error: &SpecError, expected: &str) {
    match error {
        SpecError::InvalidConfig { field, .. } => assert_eq!(*field, expected),
        other => panic!("expected invalid {expected}, got {other:?}"),
    }
    assert_eq!(error.code(), "invalid_config");
}

async fn seeded() -> Result<(impl Sized, Arc<Pool>, SecretStore, tempfile::TempDir)> {
    let (database, pool) = registry_database().await?;
    pool.get()
        .await?
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'spec-global'), ($2, 'spec-project'),
             ($3, 'spec-bare') ON CONFLICT (id) DO NOTHING",
            &[&global(), &PROJECT, &BARE_PROJECT],
        )
        .await?;
    let pool = Arc::new(pool);
    let home = tempfile::tempdir()?;
    let secrets = SecretStore::new(pool.clone(), home.path().to_path_buf());
    Ok((database, pool, secrets, home))
}

async fn set_secret(
    secrets: &SecretStore,
    name: &str,
    value: &str,
    project: Option<Uuid>,
) -> Result<()> {
    secrets
        .set_in(name, value, "mcp_server", None, project)
        .await
        .map_err(|error| anyhow::anyhow!("store the row's secret: {error}"))
}

#[tokio::test]
async fn disabled_row_refuses_before_reading_secrets() {
    let mut row = row("stdio");
    row.enabled = false;
    row.env = Some(json!({"TOKEN": "$secret:never_read"}));
    let error = refusal(offline_build(&row).await, "disabled row");
    assert!(matches!(error, SpecError::Disabled { .. }), "{error:?}");
    assert_eq!(error.code(), "disabled");
    assert_eq!(error.to_string(), "Server 'fixture-server' is disabled");
}

#[tokio::test]
async fn websocket_refuses_and_oauth_refuses_on_http_and_sse_only() {
    let error = refusal(offline_build(&row("websocket")).await, "websocket");
    assert!(
        matches!(error, SpecError::UnsupportedTransport { ref transport, .. } if transport == "websocket"),
        "{error:?}"
    );
    assert_eq!(error.code(), "unsupported_transport");

    for transport in ["http", "sse"] {
        let mut oauth = row(transport);
        oauth.requires_oauth = true;
        let error = refusal(offline_build(&oauth).await, transport);
        assert!(
            matches!(error, SpecError::AuthorizationRequired { .. }),
            "{error:?}"
        );
        assert_eq!(error.code(), "authorization_required");
    }

    let mut stdio = row("stdio");
    stdio.requires_oauth = true;
    let spec = offline_build(&stdio)
        .await
        .expect("stdio ignores requires_oauth");
    assert_eq!(spec.transport, Transport::Stdio);
    assert_eq!(spec.command.as_deref(), Some("fixture-command"));
}

#[tokio::test]
async fn stored_fields_decode_as_python_does() {
    let mut stdio = row("stdio");
    stdio.args = Some(Value::String(r#"["--mode", "safe"]"#.into()));
    stdio.env = Some(Value::String(String::new()));
    stdio.headers = Some(Value::Null);
    stdio.runtime_hook = Some("fixture-hook".into());
    stdio.connect_timeout = Some(12.5);
    let spec = offline_build(&stdio).await.expect("decoded stdio spec");
    assert_eq!(spec.id, stdio.id.to_string());
    assert_eq!(spec.args, ["--mode", "safe"]);
    assert!(spec.env.is_empty());
    assert!(spec.headers.is_empty());
    assert_eq!(spec.runtime_hook.as_deref(), Some("fixture-hook"));
    assert_eq!(spec.runtime_launch, None);
    assert_eq!(spec.connect_timeout_ms, 12_500);

    let mut http = row("http");
    http.headers = Some(json!({"X-Fixture": "plain"}));
    http.connect_timeout = None;
    let spec = offline_build(&http).await.expect("decoded http spec");
    assert_eq!(spec.transport, Transport::Http);
    assert_eq!(spec.url.as_deref(), Some("https://fixture.invalid/mcp"));
    assert_eq!(
        spec.headers,
        BTreeMap::from([("X-Fixture".to_string(), "plain".to_string())])
    );
    assert_eq!(
        spec.connect_timeout_ms, 30_000,
        "absent timeout defaults to 30 s"
    );
}

#[tokio::test]
async fn malformed_stored_fields_refuse_naming_the_field() {
    let cases: [FieldCase; 6] = [
        ("args", |row| {
            row.args = Some(Value::String("not json".into()))
        }),
        ("args", |row| row.args = Some(json!(["ok", 7]))),
        ("args", |row| row.args = Some(json!({"not": "a list"}))),
        ("env", |row| row.env = Some(json!(["not", "a", "map"]))),
        ("env", |row| row.env = Some(Value::String("{".into()))),
        ("headers", |row| row.headers = Some(json!({"X": 1}))),
    ];
    for (field, mutate) in cases {
        let mut stdio = row("stdio");
        mutate(&mut stdio);
        let error = refusal(offline_build(&stdio).await, field);
        assert_invalid(&error, field);
    }
    let mut sse = row("sse");
    sse.args = Some(Value::String("not json".into()));
    assert_invalid(&refusal(offline_build(&sse).await, "sse args JSON"), "args");
}

#[tokio::test]
async fn fields_python_accepts_on_load_pass_through() {
    for (stored, expected) in [(0.0, 0), (-1.0, 0), (f64::NAN, 0), (1e12, 4_294_967_295)] {
        let mut stdio = row("stdio");
        stdio.connect_timeout = Some(stored);
        let spec = offline_build(&stdio).await.expect("timeout passes through");
        assert_eq!(spec.connect_timeout_ms, expected, "stored {stored}");
    }

    let mut stdio = row("stdio");
    stdio.command = Some(String::new());
    let spec = offline_build(&stdio).await.expect("empty command builds");
    assert_eq!(spec.command, None);

    let mut sse = row("sse");
    sse.url = None;
    sse.args = Some(json!({"ignored": "on http and sse"}));
    let spec = offline_build(&sse).await.expect("sse builds");
    assert_eq!(spec.url, None);
    assert!(spec.args.is_empty(), "http and sse ignore stored args");
}

#[tokio::test]
async fn storage_failures_name_only_the_server() {
    let mut secret = row("stdio");
    secret.env = Some(json!({"TOKEN": "$secret:needs_the_store"}));
    let mut template = row("stdio");
    template.template_id = Some(Uuid::from_u128(4_002));
    for (built, what) in [(secret, "secret store"), (template, "template")] {
        let error = refusal(offline_build(&built).await, what);
        assert!(
            matches!(error, SpecError::Storage { what: actual, .. } if actual == what),
            "{error:?}"
        );
        assert_eq!(error.code(), "storage_unavailable");
        assert_eq!(
            error.to_string(),
            format!("Server 'fixture-server' configuration could not be read: {what} unavailable")
        );
        let debug = format!("{error:?}");
        assert!(
            !debug.contains("127.0.0.1") && !debug.contains("postgresql"),
            "{debug}"
        );
    }
}

#[tokio::test]
async fn secrets_resolve_project_first_then_global_and_never_in_the_url() -> Result<()> {
    let (_database, pool, secrets, _home) = seeded().await?;
    set_secret(&secrets, "api_key", "global-value", None).await?;
    set_secret(&secrets, "api_key", "project-value", Some(PROJECT)).await?;
    set_secret(&secrets, "holder", "$secret:api_key", Some(PROJECT)).await?;

    let mut stdio = row("stdio");
    stdio.args = Some(json!([
        "--token=$secret:api_key",
        "plain",
        "$secret:holder"
    ]));
    stdio.env = Some(json!({"TOKEN": "$secret:API_KEY", "PLAIN": "x"}));
    let spec = build_spec(&pool, &secrets, &stdio)
        .await
        .context("project stdio spec")?;
    assert_eq!(
        spec.args,
        ["--token=project-value", "plain", "$secret:api_key"],
        "a resolved value is never scanned again"
    );
    assert_eq!(spec.env["TOKEN"], "project-value");
    assert_eq!(spec.env["PLAIN"], "x");

    stdio.project_id = BARE_PROJECT;
    // holder exists only in PROJECT; this step checks the global fallback for env alone.
    stdio.args = None;
    let spec = build_spec(&pool, &secrets, &stdio)
        .await
        .context("fallback spec")?;
    assert_eq!(
        spec.env["TOKEN"], "global-value",
        "a project without it reads global"
    );

    let mut http = row("http");
    http.project_id = global();
    http.url = Some("https://fixture.invalid/$secret:api_key".into());
    http.headers = Some(json!({"Authorization": "Bearer $secret:api_key"}));
    let spec = build_spec(&pool, &secrets, &http)
        .await
        .context("global http spec")?;
    assert_eq!(spec.headers["Authorization"], "Bearer global-value");
    assert_eq!(
        spec.url.as_deref(),
        Some("https://fixture.invalid/$secret:api_key")
    );
    Ok(())
}

#[tokio::test]
async fn missing_secrets_refuse_naming_each_once_without_values() -> Result<()> {
    let (_database, pool, secrets, _home) = seeded().await?;
    set_secret(&secrets, "present", SECRET_VALUE, Some(PROJECT)).await?;

    let mut stdio = row("stdio");
    // Stored order, not key order: Z comes before A.
    stdio.headers = Some(json!(
        r#"{"Z-Fixture": "$secret:absent_three", "A-Fixture": "$secret:absent_zero"}"#
    ));
    stdio.env = Some(json!({"FIRST": "$secret:absent_two", "SECOND": "$secret:present"}));
    stdio.args = Some(json!([
        "$secret:absent_one",
        "$secret:present",
        "$secret:absent_one"
    ]));
    let error = refusal(build_spec(&pool, &secrets, &stdio).await, "missing");
    match &error {
        SpecError::NeedsConfiguration { missing, .. } => {
            assert_eq!(
                missing,
                &["absent_three", "absent_zero", "absent_two", "absent_one"]
            );
        }
        other => panic!("expected needs configuration, got {other:?}"),
    }
    assert_eq!(error.code(), "needs_configuration");
    let display = error.to_string();
    assert_eq!(
        display,
        "Server 'fixture-server' needs configuration: missing secret(s) absent_three, absent_zero, absent_two, absent_one"
    );
    assert!(!format!("{error:?}").contains(SECRET_VALUE));
    Ok(())
}

#[tokio::test]
async fn a_secret_may_not_bring_in_the_daemons_variables() -> Result<()> {
    let (_database, pool, secrets, _home) = seeded().await?;
    for (name, value) in [
        ("whole", "${DATABASE_URL}"),
        ("prefixed", "x${gobby_fixture:-fixture-sensitive-value}"),
        ("first", "${DATABASE"),
        ("second", "_URL}"),
        ("swallows", "${GOBBY_X:-"),
        ("recased", "${database_url:-"),
        ("harmless", "${HOME}"),
    ] {
        set_secret(&secrets, name, value, Some(PROJECT)).await?;
    }
    let mut stdio = row("stdio");
    for text in [
        "$secret:whole",
        "$secret:prefixed",
        "$secret:first$secret:second",
        // One reference before and after, but to another variable.
        "$secret:swallows ${DATABASE_URL}",
        // The same name in another case is another variable to the host.
        "$secret:recased ${DATABASE_URL}",
    ] {
        stdio.args = None;
        stdio.env = Some(json!({"MINE": text}));
        let error = refusal(build_spec(&pool, &secrets, &stdio).await, text);
        assert_eq!(error.code(), "reserved_secret_value");
        assert_eq!(
            error.to_string(),
            "Server 'fixture-server' setting env \"MINE\": a secret may not use DATABASE_URL \
             or a variable that starts with GOBBY_"
        );
        stdio.env = None;
        stdio.args = Some(json!([text]));
        let error = refusal(build_spec(&pool, &secrets, &stdio).await, text);
        assert!(error.to_string().contains("setting args:"), "{error}");
        assert!(!format!("{error:?}").contains(SECRET_VALUE));
    }

    // Served as today: other placeholders in secrets, and one an existing entry holds itself.
    stdio.args = Some(json!(["${DATABASE_URL}$secret:harmless"]));
    stdio.env = Some(json!({"MINE": "$secret:harmless"}));
    let spec = build_spec(&pool, &secrets, &stdio).await?;
    assert_eq!(spec.args, ["${DATABASE_URL}${HOME}"]);
    assert_eq!(spec.env["MINE"], "${HOME}");

    let mut http = row("http");
    http.headers = Some(json!({"X-Fixture": "$secret:whole"}));
    let spec = build_spec(&pool, &secrets, &http).await?;
    assert_eq!(spec.headers["X-Fixture"], "${DATABASE_URL}");
    Ok(())
}

#[tokio::test]
async fn runtime_launch_comes_from_the_rows_template() -> Result<()> {
    let (_database, pool, secrets, _home) = seeded().await?;
    let launch = json!({"config_file": {"argument": "--fixture-config", "content": {"k": "v"}}});
    let connection = pool.get().await?;
    let mut templates = Vec::new();
    for (name, definition) in [
        (
            "spec-with-launch",
            json!({"name": "spec-with-launch", "transport": "stdio", "command": "c",
                   "runtime_launch": launch}),
        ),
        (
            "spec-without-launch",
            json!({"name": "spec-without-launch", "transport": "stdio", "command": "c"}),
        ),
    ] {
        let id: Uuid = connection
            .query_one(
                "INSERT INTO mcp_server_templates
                     (id, name, project_id, owner, enabled, definition, definition_hash)
                 VALUES (gen_random_uuid(), $1, $2, 'gobby', true, $3, 'fixture-template')
                 RETURNING id",
                &[&name, &global(), &definition],
            )
            .await?
            .get(0);
        templates.push(id);
    }
    drop(connection);

    let mut stdio = row("stdio");
    stdio.template_id = Some(templates[0]);
    let spec = build_spec(&pool, &secrets, &stdio)
        .await
        .context("templated spec")?;
    assert_eq!(spec.runtime_launch, Some(launch));

    stdio.template_id = Some(templates[1]);
    let spec = build_spec(&pool, &secrets, &stdio)
        .await
        .context("template without launch")?;
    assert_eq!(spec.runtime_launch, None);
    assert_eq!(
        spec.command.as_deref(),
        Some("fixture-command"),
        "no re-expansion"
    );

    stdio.template_id = Some(Uuid::from_u128(4_003));
    let spec = build_spec(&pool, &secrets, &stdio)
        .await
        .context("absent template")?;
    assert_eq!(
        spec.runtime_launch, None,
        "an absent template is not a refusal"
    );
    Ok(())
}
