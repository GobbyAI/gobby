use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use axum::body::{Body, to_bytes};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue, Method, Request, Response};
use gobby_core::admission::{Admission, AgentClaims, Caller, Confinement};
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, config_channel,
};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::project::GLOBAL_PROJECT_ID;
use gobby_core::route_family::{BoxFut, RouteFamily};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use uuid::Uuid;

use super::{NativeTemplateList, Requested, TEMPLATES_PATH, answer, requested};
use crate::front_door::admission::agent::AuthorityUnavailable;
use crate::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use crate::front_door::auth::AuthState;
use crate::front_door::health::BackendState;
use crate::front_door::registry::FAMILIES;
use crate::front_door::routes::RouteTable;
use crate::front_door::{FrontDoor, FrontDoorState};
use crate::mcp::registry::tests::registry_database;
use crate::mcp::surface::{GatewayMount, GatewaySurface};

const PROJECT: Uuid = Uuid::from_u128(0x7e01);
const FOREIGN: Uuid = Uuid::from_u128(0x7e02);
const UNKNOWN: Uuid = Uuid::from_u128(0x7e03);
const CALLER: &str = "x-gobby-caller-project-id";
const SELECTED: &str = "x-gobby-project-id";
const PYTHON_REPLY: &str = r#"{"from":"python"}"#;
const UNRESOLVED: &str = r#"{"detail":{"success":false,"error":"project_scope_unresolved","error_code":"project_scope_unresolved"}}"#;
const MISSING_AUTH: &str = r#"{"error":"Authentication required. CLI clients need an API key in bootstrap.yaml and gdaemon (run 'gobby auth login'). Browsers: log in.","code":"missing_auth"}"#;
const GENERIC_500: &str =
    r#"{"status":"error","message":"Internal server error","error_logged":true}"#;
const HUB_503: &str = r#"{"status":"error","message":"Hub temporarily unavailable"}"#;
/// The fixed native refusal of a bound `GET` marked as an upgrade.
const UPGRADE_REFUSED: &str = r#"{"status":"error","message":"Upgrade not supported"}"#;
const PEER: ([u8; 4], u16) = ([127, 0, 0, 1], 50_000);

fn global() -> Uuid {
    GLOBAL_PROJECT_ID.parse().expect("the global project id")
}

fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        map.append(*name, HeaderValue::from_str(value).expect("a header value"));
    }
    map
}

/// A template definition the parser accepts.
fn valid(description: &str) -> Value {
    json!({
        "name": "stored-name",
        "version": 1,
        "transport": "stdio",
        "command": "fixture-command",
        "description": description,
    })
}

async fn seed_projects(pool: &Pool, ids: &[Uuid]) -> Result<()> {
    let connection = pool.get().await?;
    for id in ids {
        connection
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, $2) ON CONFLICT (id) DO NOTHING",
                &[id, &format!("fixture-{id}")],
            )
            .await?;
    }
    Ok(())
}

async fn seed(
    pool: &Pool,
    project: Uuid,
    name: &str,
    owner: &str,
    enabled: bool,
    definition: Value,
) -> Result<()> {
    pool.get()
        .await?
        .execute(
            "INSERT INTO mcp_server_templates
                 (id, name, project_id, owner, enabled, definition, definition_hash)
             VALUES (gen_random_uuid(), $1, $2, $3, $4, $5, 'fixture-template')",
            &[&name, &project, &owner, &enabled, &definition],
        )
        .await?;
    Ok(())
}

/// The status, content type and body of a response.
async fn read(response: Response<Body>) -> (u16, Option<String>, String) {
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("a response body");
    (
        status,
        content_type,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

/// The body of a native listing.
fn listing(templates: Value) -> String {
    json!({"success": true, "templates": templates}).to_string()
}

async fn answered(
    pool: &Pool,
    query: Option<&str>,
    pairs: &[(&'static str, &str)],
) -> (u16, String) {
    let (status, content_type, body) = read(answer(pool, query, &headers(pairs)).await).await;
    assert_eq!(content_type.as_deref(), Some("application/json"));
    (status, body)
}

/// The names, scopes and owners a listing holds, in order.
fn rows(body: &str) -> Vec<(String, String, String)> {
    let body: Value = serde_json::from_str(body).expect("a JSON listing");
    body["templates"]
        .as_array()
        .expect("a template list")
        .iter()
        .map(|entry| {
            (
                entry["name"].as_str().unwrap_or_default().to_owned(),
                entry["scope"].as_str().unwrap_or_default().to_owned(),
                entry["owner"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

fn row(name: &str, scope: &str, owner: &str) -> (String, String, String) {
    (name.to_owned(), scope.to_owned(), owner.to_owned())
}

/// A query, its headers, and the project it should name.
type Case = (String, Vec<(&'static str, String)>, Requested);

#[test]
fn the_request_names_its_project_as_python_does() {
    let global = global();
    let project = PROJECT.to_string();
    let foreign = FOREIGN.to_string();
    let upper = PROJECT.to_string().to_uppercase();
    let simple = PROJECT.simple().to_string();
    // Postgres reads braces around the whole id, and a hyphen after any group of four.
    let braced = format!("{{{}}}", simple.to_uppercase());
    let quads = simple
        .as_bytes()
        .chunks(4)
        .map(|quad| String::from_utf8_lossy(quad).into_owned())
        .collect::<Vec<_>>()
        .join("-");
    let cases: Vec<Case> = vec![
        // An explicit global scope wins over every id, read or not.
        (
            format!("scope=%20global%1F&project_id={foreign}"),
            vec![(CALLER, project.clone())],
            Requested::Given(global),
        ),
        (
            "scope=global".into(),
            vec![(CALLER, "not-a-uuid".into())],
            Requested::Given(global),
        ),
        // The caller header, then the project header, each taken without a lookup.
        (
            String::new(),
            vec![(CALLER, project.clone())],
            Requested::Given(PROJECT),
        ),
        (
            String::new(),
            vec![(CALLER, "  ".into()), (SELECTED, project.clone())],
            Requested::Given(PROJECT),
        ),
        (
            String::new(),
            vec![(CALLER, project.clone()), (SELECTED, foreign.clone())],
            Requested::Given(PROJECT),
        ),
        (
            format!("project_id={foreign}&scope=project"),
            vec![(SELECTED, format!(" {project} "))],
            Requested::Given(PROJECT),
        ),
        (
            "project_id=not-a-uuid".into(),
            vec![(CALLER, project.clone())],
            Requested::Given(PROJECT),
        ),
        (
            String::new(),
            vec![(CALLER, braced.clone())],
            Requested::Given(PROJECT),
        ),
        (
            String::new(),
            vec![(SELECTED, quads.clone())],
            Requested::Given(PROJECT),
        ),
        // An explicit project id: stripped, the last value of a repeated key.
        (
            format!("project_id={foreign}"),
            vec![],
            Requested::Explicit(FOREIGN),
        ),
        (
            format!("project_id={project}&project_id={foreign}"),
            vec![],
            Requested::Explicit(FOREIGN),
        ),
        (
            format!("project_id=%20{foreign}+"),
            vec![],
            Requested::Explicit(FOREIGN),
        ),
        (
            format!("project_id={upper}"),
            vec![],
            Requested::Explicit(PROJECT),
        ),
        (
            format!("project_id={braced}"),
            vec![],
            Requested::Explicit(PROJECT),
        ),
        (
            format!("project_id={quads}"),
            vec![],
            Requested::Explicit(PROJECT),
        ),
        (
            format!("scope=project&project_id={project}"),
            vec![],
            Requested::Explicit(PROJECT),
        ),
        // A project scope naming no project cannot be resolved.
        ("scope=project".into(), vec![], Requested::Unresolved),
        ("scope=+project+".into(), vec![], Requested::Unresolved),
        // Blank and unknown values fall back to the global scope.
        (
            "project_id=&scope=".into(),
            vec![],
            Requested::Given(global),
        ),
        ("scope=other".into(), vec![], Requested::Given(global)),
        (String::new(), vec![], Requested::Given(global)),
        // A header Postgres refuses is Python's 500; a refused project_id finds no project.
        (
            String::new(),
            vec![(CALLER, "not-a-uuid".into())],
            Requested::Malformed,
        ),
        (
            String::new(),
            vec![(CALLER, format!("urn:uuid:{project}"))],
            Requested::Malformed,
        ),
        (
            String::new(),
            vec![(SELECTED, format!("{{{simple}"))],
            Requested::Malformed,
        ),
        (
            String::new(),
            vec![(CALLER, format!("{quads}-"))],
            Requested::Malformed,
        ),
        (
            "project_id=not-a-uuid".into(),
            vec![],
            Requested::Unresolved,
        ),
        (
            format!("project_id=urn:uuid:{project}"),
            vec![],
            Requested::Unresolved,
        ),
        (
            format!("project_id={simple}}}"),
            vec![],
            Requested::Unresolved,
        ),
        (
            format!("project_id={project}-"),
            vec![],
            Requested::Unresolved,
        ),
    ];
    let observed: Vec<_> = cases
        .iter()
        .map(|(query, pairs, _)| {
            let pairs: Vec<(&'static str, &str)> = pairs
                .iter()
                .map(|(name, value)| (*name, value.as_str()))
                .collect();
            let query = (!query.is_empty()).then_some(query.as_str());
            (query, pairs.clone(), requested(query, &headers(&pairs)))
        })
        .collect();
    let expected: Vec<_> = cases
        .iter()
        .map(|(query, pairs, outcome)| {
            let pairs: Vec<(&'static str, &str)> = pairs
                .iter()
                .map(|(name, value)| (*name, value.as_str()))
                .collect();
            (
                (!query.is_empty()).then_some(query.as_str()),
                pairs,
                *outcome,
            )
        })
        .collect();
    assert_eq!(observed, expected);
}

#[tokio::test]
async fn the_listing_has_pythons_shape_and_hides_defaults() -> Result<()> {
    let (_database, pool) = registry_database().await?;
    seed_projects(&pool, &[global()]).await?;
    seed(
        &pool,
        global(),
        "fixture-template",
        "user",
        true,
        json!({
            "name": "stored-name",
            "version": 1,
            "transport": "stdio",
            "command": "fixture-command",
            "description": "Fixture template ✓",
            "params": [
                {"name": "plain"},
                {
                    "name": "token",
                    "required": true,
                    "secret": true,
                    "env": "FIXTURE_TOKEN",
                    "default_secret": "$secret:fixture_token",
                    "description": "The token",
                },
                {
                    "name": "mode",
                    "arg_flag": "--mode",
                    "default": "fast",
                    "choices": ["fast", "slow"],
                    "env_values": {"fast": "fixture-fast"},
                },
            ],
        }),
    )
    .await?;
    let expected = listing(json!([{
        "name": "fixture-template",
        "description": "Fixture template ✓",
        "owner": "user",
        "scope": "global",
        "params": [
            {
                "name": "plain",
                "required": false,
                "secret": false,
                "env": null,
                "arg_flag": null,
                "choices": [],
                "description": "",
            },
            {
                "name": "token",
                "required": true,
                "secret": true,
                "env": "FIXTURE_TOKEN",
                "arg_flag": null,
                "choices": [],
                "description": "The token",
            },
            {
                "name": "mode",
                "required": false,
                "secret": false,
                "env": null,
                "arg_flag": "--mode",
                "choices": ["fast", "slow"],
                "description": "",
            },
        ],
    }]));
    assert_eq!(answered(&pool, None, &[]).await, (200, expected));
    Ok(())
}

#[tokio::test]
async fn project_rows_shadow_global_rows_in_codepoint_order() -> Result<()> {
    let (_database, pool) = registry_database().await?;
    seed_projects(&pool, &[global(), PROJECT, FOREIGN]).await?;
    for name in ["zeta", "alpha", "Beta", "épée"] {
        seed(&pool, global(), name, "user", true, valid(name)).await?;
    }
    seed(
        &pool,
        PROJECT,
        "alpha",
        "project-owner",
        false,
        valid("shadow"),
    )
    .await?;
    seed(&pool, PROJECT, "mid", "project-owner", true, valid("mid")).await?;
    seed(
        &pool,
        FOREIGN,
        "foreign-only",
        "user",
        true,
        valid("foreign"),
    )
    .await?;
    let project = PROJECT.to_string();

    let (status, body) = answered(&pool, None, &[(CALLER, project.as_str())]).await;
    assert_eq!(status, 200);
    assert_eq!(
        rows(&body),
        [
            row("Beta", "global", "user"),
            row("alpha", "project", "project-owner"),
            row("mid", "project", "project-owner"),
            row("zeta", "global", "user"),
            row("épée", "global", "user"),
        ]
    );

    let (status, body) = answered(&pool, None, &[]).await;
    assert_eq!(status, 200);
    assert_eq!(
        rows(&body),
        [
            row("Beta", "global", "user"),
            row("alpha", "global", "user"),
            row("zeta", "global", "user"),
            row("épée", "global", "user"),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn a_definition_the_parser_refuses_lists_only_its_public_fields() -> Result<()> {
    let (_database, pool) = registry_database().await?;
    seed_projects(&pool, &[global(), PROJECT]).await?;
    // Every definition here fails the parse. Python lists its raw params and description;
    // the native listing keeps only the seven public param fields, each typed, so defaults,
    // per-choice values and unknown or nested metadata never leave (a named difference).
    let cases = [
        // A public field is kept; the three sensitive fields and unknown metadata are not.
        (
            "raw-listed",
            json!({
                "name": "stored-name",
                "version": 1,
                "description": "Raw text",
                "params": [{
                    "name": "loose",
                    "env": "FIXTURE_LOOSE",
                    "weight": 3,
                    "default": "fixture-default",
                    "default_secret": "$secret:fixture_raw",
                    "env_values": {"fast": "fixture-env-value"},
                    "nested": {"default": "fixture-nested"},
                }],
            }),
        ),
        // Entries that are no object, or carry no string name, are left out; a field of the
        // wrong type takes its default, and choices must all be strings.
        (
            "raw-malformed",
            json!({
                "version": 1,
                "params": [
                    "fixture-string-entry",
                    7,
                    {"required": true},
                    {"name": 5},
                    {
                        "name": "typed",
                        "required": "yes",
                        "secret": 1,
                        "env": 3,
                        "arg_flag": ["--fixture"],
                        "choices": ["fast", 2],
                        "description": {"default": "fixture-leak"},
                    },
                ],
            }),
        ),
        // A description that is no string lists as empty, numbers included.
        (
            "raw-number",
            json!({"version": 1, "transport": "stdio", "description": 7}),
        ),
        (
            "raw-float",
            json!({"version": 1, "description": 0.5, "params": [{"name": "p", "weight": 0.5}]}),
        ),
        // Params that are no list list as empty.
        (
            "raw-string-params",
            json!({"version": 1, "description": "d", "params": "ab"}),
        ),
        (
            "raw-object-params",
            json!({"version": 1, "params": {"default_secret": "$secret:fixture_object"}}),
        ),
        // Falsy or absent fields list as an empty list and an empty description.
        (
            "raw-empty",
            json!({"version": 1, "description": false, "params": []}),
        ),
        // Python's parser refuses a version that is no integer and lists the raw params; the
        // native listing projects them like any other refused definition.
        (
            "raw-float-version",
            json!({
                "name": "n",
                "version": 2.5,
                "transport": "stdio",
                "command": "fixture-command",
                "description": "Float version",
                "params": [{
                    "name": "q",
                    "secret": true,
                    "default_secret": "$secret:fixture_float",
                    "env_values": {"fast": "fixture-float-env"},
                }],
            }),
        ),
        // Python's storage decodes a string that encodes an object; its public fields list.
        (
            "raw-json-string",
            json!(
                json!({
                    "description": "Encoded",
                    "params": [{
                        "name": "s",
                        "secret": true,
                        "default_secret": "$secret:fixture_encoded",
                    }],
                })
                .to_string()
            ),
        ),
        // Python's storage refuses a list, pairs included, and fails the whole listing; here
        // the row lists empty public metadata (a named difference).
        (
            "raw-pairs",
            json!([
                ["version", 1],
                ["transport", "stdio"],
                ["command", "fixture-command"],
                ["description", "Paired"],
                ["params", [{
                    "name": "pk",
                    "secret": true,
                    "default_secret": "$secret:fixture_pairs",
                }]],
            ]),
        ),
        // Any other definition that is no object, a string that encodes none included, lists
        // empty public metadata and keeps its row; Python fails the whole listing on a non-object
        // row (a named difference). Strict decoding refuses the encoded NaN below, so its row
        // lists empty public metadata, where Python's json.loads accepts NaN and its fallback
        // lists the description "fixture-nan" with empty params (a separate named difference).
        (
            "raw-nan-string",
            json!(r#"{"description": "fixture-nan", "x": NaN}"#),
        ),
        ("raw-array-definition", json!(["fixture-entry"])),
        ("raw-number-definition", json!(7)),
        ("raw-string-definition", json!("fixture-definition")),
    ];
    for (name, definition) in &cases {
        seed(&pool, PROJECT, name, "user", true, definition.clone()).await?;
    }
    let defaults = |name: &str| {
        json!({
            "name": name,
            "required": false,
            "secret": false,
            "env": null,
            "arg_flag": null,
            "choices": [],
            "description": "",
        })
    };
    let entry = |name: &str, description: &str, params: Value| {
        json!({
            "name": name,
            "description": description,
            "owner": "user",
            "scope": "project",
            "params": params,
        })
    };
    let secret = |name: &str| {
        let mut param = defaults(name);
        param["secret"] = json!(true);
        param
    };
    let expected = listing(json!([
        entry("raw-array-definition", "", json!([])),
        entry("raw-empty", "", json!([])),
        entry("raw-float", "", json!([defaults("p")])),
        entry("raw-float-version", "Float version", json!([secret("q")])),
        entry("raw-json-string", "Encoded", json!([secret("s")])),
        entry(
            "raw-listed",
            "Raw text",
            json!([{
                "name": "loose",
                "required": false,
                "secret": false,
                "env": "FIXTURE_LOOSE",
                "arg_flag": null,
                "choices": [],
                "description": "",
            }]),
        ),
        entry("raw-malformed", "", json!([defaults("typed")])),
        entry("raw-nan-string", "", json!([])),
        entry("raw-number", "", json!([])),
        entry("raw-number-definition", "", json!([])),
        entry("raw-object-params", "", json!([])),
        entry("raw-pairs", "", json!([])),
        entry("raw-string-definition", "", json!([])),
        entry("raw-string-params", "d", json!([])),
    ]));
    let project = PROJECT.to_string();
    let (status, body) = answered(&pool, None, &[(CALLER, project.as_str())]).await;
    for needle in [
        "fixture-default",
        "fixture_raw",
        "fixture-env-value",
        "fixture-nested",
        "fixture-leak",
        "fixture_object",
        "fixture_float",
        "fixture-float-env",
        "fixture_pairs",
        "fixture_encoded",
        "fixture-nan",
        "Paired",
        "weight",
    ] {
        assert!(!body.contains(needle), "{needle} left the daemon: {body}");
    }
    assert_eq!((status, body), (200, expected));
    Ok(())
}

#[tokio::test]
async fn an_explicit_project_must_exist_and_a_header_is_taken_as_given() -> Result<()> {
    let (_database, pool) = registry_database().await?;
    seed_projects(&pool, &[global(), PROJECT]).await?;
    seed(&pool, global(), "shared", "user", true, valid("shared")).await?;
    seed(&pool, PROJECT, "own", "user", true, valid("own")).await?;
    let project = PROJECT.to_string();
    let unknown = UNKNOWN.to_string();
    let global_id = global().to_string();

    let explicit = format!("project_id={project}");
    let (status, body) = answered(&pool, Some(&explicit), &[]).await;
    assert_eq!(
        (status, rows(&body)),
        (
            200,
            vec![
                row("own", "project", "user"),
                row("shared", "global", "user")
            ]
        )
    );

    let explicit_global = format!("project_id={global_id}");
    let (status, body) = answered(&pool, Some(&explicit_global), &[]).await;
    assert_eq!(
        (status, rows(&body)),
        (200, vec![row("shared", "global", "user")])
    );

    let missing = format!("project_id={unknown}");
    assert_eq!(
        answered(&pool, Some(&missing), &[]).await,
        (400, UNRESOLVED.to_owned())
    );
    assert_eq!(
        answered(&pool, Some("scope=project"), &[]).await,
        (400, UNRESOLVED.to_owned())
    );

    let (status, body) = answered(&pool, None, &[(CALLER, unknown.as_str())]).await;
    assert_eq!(
        (status, rows(&body)),
        (200, vec![row("shared", "global", "user")])
    );
    Ok(())
}

type Targets = Arc<Mutex<Vec<String>>>;

/// A loopback stand-in for Python: it records each request target and answers
/// [`PYTHON_REPLY`].
async fn python() -> (SocketAddr, Targets) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("python stub");
    let address = listener.local_addr().expect("python stub address");
    let targets: Targets = Arc::default();
    let record = Arc::clone(&targets);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let record = Arc::clone(&record);
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0_u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    match stream.read(&mut byte).await {
                        Ok(1) => head.push(byte[0]),
                        _ => return,
                    }
                }
                let text = String::from_utf8_lossy(&head).into_owned();
                let target = text.split(' ').nth(1).unwrap_or_default().to_owned();
                record.lock().expect("targets").push(target);
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{PYTHON_REPLY}",
                    PYTHON_REPLY.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    (address, targets)
}

fn targets(targets: &Targets) -> Vec<String> {
    targets.lock().expect("targets").clone()
}

/// A pool whose every checkout fails: nothing listens on port 9.
fn failing_pool() -> Pool {
    Pool::build(
        "postgresql://gobby_daemon_runtime@127.0.0.1:9/gobby",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-template-list-test".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )
    .expect("a lazy pool builds without connecting")
}

/// A door state relaying to `python`, with a serve pool when one is given and the native
/// answer bound when `bound`.
fn state(python: SocketAddr, pool: Option<Arc<Pool>>, bound: bool) -> FrontDoorState {
    let mut extensions = Extensions::new();
    if bound {
        extensions.insert(NativeTemplateList);
    }
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let auth = AuthState::new("fixture-secret".into(), None, Default::default()).expect("auth");
    let mut state = FrontDoorState::new(python, BackendState::Down, Arc::new(auth));
    state.context = Arc::new(FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: pool,
        config,
        home: PathBuf::new(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions,
    }));
    state
}

fn get(target: &str, pairs: &[(&str, &str)]) -> Request<Body> {
    let mut request = Request::builder().method(Method::GET).uri(target);
    for (name, value) in pairs {
        request = request.header(*name, *value);
    }
    request.body(Body::empty()).expect("a request")
}

fn confinement() -> Confinement {
    Confinement {
        user_id: "fixture-user".into(),
        project_id: PROJECT.to_string(),
        session_id: None,
        run_id: None,
        expires_at: i64::MAX,
    }
}

/// What the gateway surface answers a request it claimed, or `None` when it passes the
/// request on to the upgrade splice.
async fn claimed(state: &FrontDoorState, request: Request<Body>) -> Option<(u16, String)> {
    match GatewaySurface
        .serve_claim(state, SocketAddr::from(PEER), request)
        .await
    {
        Ok(_) => None,
        Err(response) => {
            let (status, _, body) = read(response).await;
            Some((status, body))
        }
    }
}

/// What the gateway surface answers a claimed request that is no upgrade.
async fn surface(state: &FrontDoorState, request: Request<Body>) -> (u16, String) {
    claimed(state, request)
        .await
        .expect("a claimed request that is no upgrade is answered")
}

#[tokio::test]
async fn a_failing_hub_answers_as_python_does() {
    let pool = failing_pool();
    let project = PROJECT.to_string();
    let explicit = format!("project_id={project}");
    let observed = vec![
        // The existence check fails closed, as Python's does.
        answered(&pool, Some(&explicit), &[]).await,
        answered(&pool, Some("project_id=not-a-uuid"), &[]).await,
        // A header Postgres would refuse is checked before any pool checkout, so it answers
        // the fixed 500 even while the hub is out of reach (Python, whose checkout fails
        // first, answers 503 then: a named difference).
        answered(&pool, None, &[(CALLER, "not-a-uuid")]).await,
        // A listing the hub fails.
        answered(&pool, None, &[]).await,
        answered(&pool, None, &[(CALLER, project.as_str())]).await,
    ];
    assert_eq!(
        observed,
        [
            (400, UNRESOLVED.to_owned()),
            (400, UNRESOLVED.to_owned()),
            (500, GENERIC_500.to_owned()),
            (503, HUB_503.to_owned()),
            (503, HUB_503.to_owned()),
        ]
    );
}

#[tokio::test]
async fn a_bound_get_never_reaches_python_unless_confined() -> Result<()> {
    let (_database, pool) = registry_database().await?;
    seed_projects(&pool, &[global()]).await?;
    seed(&pool, global(), "shared", "user", true, valid("shared")).await?;
    let (address, seen) = python().await;
    let target = "/api/mcp/templates?scope=global";
    let native = listing(json!([{
        "name": "shared",
        "description": "shared",
        "owner": "user",
        "scope": "global",
        "params": [],
    }]));
    let relayed = (200, PYTHON_REPLY.to_owned());
    let pool = Arc::new(pool);

    let hub_down = (503, HUB_503.to_owned());
    let global_upper = global().simple().to_string().to_uppercase();

    let unbound = state(address, Some(Arc::clone(&pool)), false);
    assert_eq!(surface(&unbound, get(target, &[])).await, relayed);
    let poolless = state(address, None, true);
    assert_eq!(surface(&poolless, get(target, &[])).await, hub_down);
    let failing = state(address, Some(Arc::new(failing_pool())), true);
    assert_eq!(surface(&failing, get(target, &[])).await, hub_down);
    let bound = state(address, Some(Arc::clone(&pool)), true);
    assert_eq!(
        surface(&bound, get(target, &[])).await,
        (200, native.clone())
    );
    // A header in a spelling Postgres reads is served natively.
    assert_eq!(
        surface(
            &bound,
            get(TEMPLATES_PATH, &[(CALLER, global_upper.as_str())])
        )
        .await,
        (200, native)
    );
    assert_eq!(
        surface(&bound, get(TEMPLATES_PATH, &[(CALLER, "not-a-uuid")])).await,
        (500, GENERIC_500.to_owned())
    );
    assert_eq!(
        surface(&bound, get("/api/mcp/templates?project_id=not-a-uuid", &[])).await,
        (400, UNRESOLVED.to_owned())
    );
    // A confined caller relays even when bound.
    let mut confined = get(target, &[]);
    confined
        .extensions_mut()
        .insert(Admission::Admitted(Caller::BrowserConfined(confinement())));
    assert_eq!(surface(&bound, confined).await, relayed);
    assert_eq!(targets(&seen), [target, target]);
    Ok(())
}

#[tokio::test]
async fn a_bound_get_marked_as_an_upgrade_is_refused_and_any_other_passes_on() {
    let (address, seen) = python().await;
    let target = "/api/mcp/templates?scope=global";
    let h2c = [("connection", "upgrade"), ("upgrade", "h2c")];
    let websocket = [
        ("connection", "keep-alive, Upgrade"),
        ("upgrade", "websocket"),
    ];
    let refused = Some((400, UPGRADE_REFUSED.to_owned()));
    let unbound = state(address, Some(Arc::new(failing_pool())), false);
    let bound = state(address, Some(Arc::new(failing_pool())), true);
    let poolless = state(address, None, true);
    let confined = || {
        let mut request = get(target, &h2c);
        request
            .extensions_mut()
            .insert(Admission::Admitted(Caller::BrowserConfined(confinement())));
        request
    };
    let mut post = get(target, &h2c);
    *post.method_mut() = Method::POST;
    let observed = vec![
        claimed(&bound, get(target, &h2c)).await,
        claimed(&bound, get(target, &websocket)).await,
        claimed(&poolless, get(target, &h2c)).await,
        claimed(&unbound, get(target, &h2c)).await,
        claimed(&unbound, get(target, &websocket)).await,
        claimed(&bound, confined()).await,
        claimed(&bound, post).await,
    ];
    assert_eq!(
        observed,
        [
            refused.clone(),
            refused.clone(),
            refused,
            None,
            None,
            None,
            None
        ]
    );
    assert!(targets(&seen).is_empty());
}

/// The claims a class B cookie confined to [`PROJECT`] is minted with.
fn claims() -> AgentClaims {
    AgentClaims {
        kind: "agent_run".into(),
        session_id: "5e000000-0000-4000-8000-0000000000a1".into(),
        project_id: PROJECT.to_string(),
        machine_id: "fixture-machine".into(),
        agent_run_id: Some("fixture-run".into()),
        managed_execution_id: None,
        iat: 0,
        exp: 0,
    }
}

/// Every class B capability is live.
struct AlwaysLive;

impl CapabilityLiveness for AlwaysLive {
    fn try_is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(true) })
    }
}

fn door(state: FrontDoorState) -> FrontDoor {
    let families = GatewayMount::Native.families(FAMILIES);
    let routes = RouteTable::new(&families, &BTreeMap::new(), &state);
    FrontDoor::new(state, routes)
}

async fn through(door: &FrontDoor, target: &str, pairs: &[(&str, &str)]) -> (u16, String) {
    let mut all = vec![("host", "127.0.0.1")];
    all.extend_from_slice(pairs);
    let response = door
        .handle(get(target, &all), SocketAddr::from(PEER), false)
        .await;
    let (status, _, body) = read(response).await;
    (status, body)
}

#[tokio::test]
async fn a_confined_caller_reaches_python_whole_bound_or_not() {
    let (address, seen) = python().await;
    let target = format!("/api/mcp/templates?project_id={PROJECT}");
    let claims = claims();
    let mut observed = Vec::new();
    for bound in [false, true] {
        let registry = Arc::new(BrowserTestingRegistry::new());
        let cookie = format!("gobby_session={}", registry.mint("fixture-user", &claims));
        let state = state(address, Some(Arc::new(failing_pool())), bound).with_browser_testing(
            BrowserTestingOwner::Native,
            registry,
            Arc::new(AlwaysLive),
        );
        let door = door(state);
        observed.push((
            bound,
            through(&door, &target, &[("cookie", cookie.as_str())]).await,
        ));
    }
    let relayed = (200, PYTHON_REPLY.to_owned());
    assert_eq!(observed, [(false, relayed.clone()), (true, relayed)]);
    assert_eq!(targets(&seen), [target.clone(), target]);
}

#[tokio::test]
async fn an_unbound_door_relays_a_python_owned_cookie_and_refuses_no_credential() {
    let (address, seen) = python().await;
    let door = door(state(address, None, false));
    let target = "/api/mcp/templates?scope=global";
    // Python owns class B here, so the minting registry never reaches the door.
    let registry = BrowserTestingRegistry::new();
    let cookie = format!("gobby_session={}", registry.mint("fixture-user", &claims()));
    assert_eq!(
        through(&door, target, &[("cookie", cookie.as_str())]).await,
        (200, PYTHON_REPLY.to_owned())
    );
    assert_eq!(
        through(&door, target, &[]).await,
        (401, MISSING_AUTH.to_owned())
    );
    assert_eq!(targets(&seen), [target]);
}
