//! The read routes of the agent-definition family on a started family: list
//! (`agents.py:181-213`), export (`:215-254`) and get by name (`:256-279`), over the stored
//! rows Python's `AgentDefinitionManager` reads (`storage/definitions/agents.py:46-57,
//! 258-283,395-410,563-586`).
//!
//! The break-glass operator reaches each route through the front door on Native, and no
//! request is forwarded. A list with no project returns every live row in name order; a
//! project narrows it to that project's rows and the global ones, and a deleted row appears
//! only on request. A row whose stored body fails validation is left out of a list, reads as
//! a `null` definition by name and fails an export with Python's 500. A project row shadows
//! the global row of its name, and with no project only global rows are found by name. A
//! stored step workflow is read back into the body. The family's gate refuses an agent before
//! any read.
//!
//! Each expected definition is the validated stored body's `exclude_none` projection, which
//! the agent model pins against Python's oracle; the recorded catalog cases replay the
//! complete documents against Python.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, Response};
use gobby_core::admission::{Admission, LOGIN_GUIDANCE, REQUEST_REJECTED};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions as ContextExtensions, FamilyContext,
    config_channel,
};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use gobby_daemon::front_door::admission::agent::AgentAuthority;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};
use gobby_templates::agent_model::{AgentDefinitionBody, InputMode};
use gobby_templates::http::{AssetTree, TemplatesFamily};
use gobby_workflows::condition::regex_specs::cap_patterns;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio_postgres::{Client, NoTls};

use super::{Authority, DETAIL, HOST, PROJECT, UNWIRED, agent, peer, refused, state};
use crate::admission_local::{BREAK_GLASS, CredentialHome};
use crate::{common, fixture_database};

/// A second project, whose rows no read for [`PROJECT`] may return.
const OTHER_PROJECT: &str = "4b000000-0000-4000-8000-000000000002";
const GLOBAL_ALPHA: &str = "71000000-0000-4000-8000-000000000001";
const PROJECT_ALPHA: &str = "71000000-0000-4000-8000-000000000002";
const BETA: &str = "71000000-0000-4000-8000-000000000003";
const BROKEN: &str = "71000000-0000-4000-8000-000000000004";
const GONE: &str = "71000000-0000-4000-8000-000000000005";
const ELSEWHERE: &str = "71000000-0000-4000-8000-000000000006";
const NOT_OBJECT: &str = "71000000-0000-4000-8000-000000000007";
/// The deletion time of [`GONE`] and its Python ISO presentation.
const GONE_AT: &str = "2026-01-02T03:04:05.123456+00:00";
/// Python's catch-all answer (`agents.py:211-213,252-254,277-279`).
pub(super) const INTERNAL: &str = "Internal server error";
pub(super) const QUIET: Duration = Duration::from_millis(200);

/// The synthetic bundled templates the family is started with (approved ruling 1 on
/// `has_template_update`, coordinator message `127311b5`). Python keys a template by its
/// declared name (`workflows/template_hashes.py:143-166`), reads only the directory's own
/// `*.yaml` files, and leaves out a template that fails validation:
/// - alpha matches the global alpha row up to `enabled` and defaults, and differs from the
///   project alpha row;
/// - a file under another stem declares the elsewhere row's name and differs from it;
/// - gone's template fails validation, so the gone row has none;
/// - a nested file and a `.yml` file name beta, which therefore has no template;
/// - the widened, scalar, stepped, patterned, conditioned, filtered and prose files name no
///   stored row; the write routes import them.
static TEMPLATES: AssetTree = AssetTree::new(&[
    (
        "workflows/agents/synthetic-alpha.yaml",
        b"name: synthetic-alpha\ndescription: global alpha\nsources:\n- catalog\n\
          prompts:\n  agent: Synthetic agent prompt.\nworkflows:\n  rule_selectors: {}\n",
    ),
    (
        "workflows/agents/synthetic-renamed.yaml",
        b"name: synthetic-elsewhere\ndescription: drifted\n\
          prompts:\n  agent: Synthetic agent prompt.\nworkflows:\n  rule_selectors: {}\n",
    ),
    (
        "workflows/agents/synthetic-gone.yaml",
        b"name: synthetic-gone\nworkflows: not a mapping\n",
    ),
    (
        "workflows/agents/nested/synthetic-beta.yaml",
        b"name: synthetic-beta\ndescription: nested\n\
          prompts:\n  agent: Synthetic agent prompt.\nworkflows:\n  rule_selectors: {}\n",
    ),
    (
        "workflows/agents/synthetic-beta.yml",
        b"name: synthetic-beta\ndescription: not yaml\n\
          prompts:\n  agent: Synthetic agent prompt.\nworkflows:\n  rule_selectors: {}\n",
    ),
    (
        "workflows/agents/synthetic-widened.yaml",
        b"name: synthetic-widened\nnetwork: trusted\n\
          prompts:\n  agent: Synthetic agent prompt.\nworkflows:\n  rule_selectors: {}\n",
    ),
    ("workflows/agents/synthetic-scalar.yaml", b"a scalar\n"),
    (
        "workflows/agents/synthetic-stepped.yaml",
        b"name: synthetic-stepped\ndescription: stepped\n\
          prompts:\n  agent: Synthetic agent prompt.\nworkflows:\n  rule_selectors: {}\n\
          step_workflow: {exit_condition: \"current_step == 'finish'\", steps: [{name: begin, \
          transitions: [{to: finish, when: \"variables.get('ready')\"}]}, {name: finish}]}\n",
    ),
    (
        "workflows/agents/synthetic-patterned.yaml",
        b"name: synthetic-patterned\nprompts:\n  agent: Synthetic agent prompt.\n\
          workflows: {rule_selectors: {}, variables: {pattern: xxxxxxxxx}}\n",
    ),
    (
        "workflows/agents/synthetic-patterned-steps.yaml",
        b"name: synthetic-patterned-steps\nprompts:\n  agent: Synthetic agent prompt.\n\
          workflows: {rule_selectors: {}}\n\
          step_workflow: {variables: {pattern: xxxxxxxxx}, steps: [{name: begin}]}\n",
    ),
    (
        "workflows/agents/synthetic-conditioned.yaml",
        b"name: synthetic-conditioned\nprompts:\n  agent: Synthetic agent prompt.\n\
          workflows: {rule_selectors: {}}\n\
          step_workflow: {exit_condition: \"write_paths_match(event, variables, 'xxxxxxxxx')\", \
          steps: [{name: begin}]}\n",
    ),
    (
        "workflows/agents/synthetic-filtered.yaml",
        b"name: synthetic-filtered\n\
          prompts: {agent: \"{{ note | regex_search('xxxxxxxxx') }}\"}\n\
          workflows: {rule_selectors: {}}\n",
    ),
    (
        "workflows/agents/synthetic-prose.yaml",
        b"name: synthetic-prose\n\
          prompts: {agent: \"Call write_paths_match(event, variables, 'xxxxxxxxx') first.\"}\n\
          workflows: {rule_selectors: {}}\n",
    ),
]);

/// A stored body: a valid minimal definition named `name`, with `extra` over it. The
/// default `spawn` surface needs the agent prompt block.
fn body(name: &str, extra: Value) -> Value {
    let mut body = json!({
        "name": name,
        "prompts": {"agent": "Synthetic agent prompt."},
        "workflows": {"rule_selectors": {}},
    });
    let (Value::Object(target), Value::Object(extra)) = (&mut body, extra) else {
        panic!("a fixture body is an object");
    };
    target.extend(extra);
    body
}

/// The global alpha body, which carries its own `enabled` and a defaulted provider that its
/// template omits: neither is drift.
fn global_alpha() -> Value {
    body(
        "synthetic-alpha",
        json!({
            "description": "global alpha",
            "sources": ["catalog"],
            "enabled": false,
            "provider": "inherit",
        }),
    )
}

fn project_alpha() -> Value {
    body(
        "synthetic-alpha",
        json!({"description": "project alpha", "provider": "endpoint:local-model"}),
    )
}

/// The beta body as stored: no step workflow, which its child row carries.
fn beta() -> Value {
    body(
        "synthetic-beta",
        json!({
            "surfaces": ["persona"],
            "prompts": {"persona": "Synthetic persona prompt."},
        }),
    )
}

/// The step workflow stored in beta's child row.
fn beta_steps() -> Value {
    json!({
        "variables": {"mode": "synthetic"},
        "exit_condition": "synthetic_done",
        "steps": [{"name": "synthetic-step"}],
    })
}

/// The beta body as read back, with its child row's step workflow.
fn beta_read() -> Value {
    let mut read = beta();
    read["step_workflow"] = beta_steps();
    read
}

fn gone() -> Value {
    body("synthetic-gone", json!({}))
}

fn elsewhere() -> Value {
    body("synthetic-elsewhere", json!({}))
}

/// A seeded definition row: id, project, name, body, source, tags and deletion time.
type SeedRow<'a> = (
    &'a str,
    Option<&'a str>,
    &'a str,
    String,
    &'a str,
    Option<&'a str>,
    Option<&'a str>,
);

/// Seeds the two projects and the definition rows every case reads.
async fn seed(client: &Client) {
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'synthetic read project'),
                                                    ($2::text::uuid, 'synthetic other project')",
            &[&PROJECT, &OTHER_PROJECT],
        )
        .await
        .expect("seed the projects");
    let rows: [SeedRow<'_>; 7] = [
        (
            GLOBAL_ALPHA,
            None,
            "synthetic-alpha",
            global_alpha().to_string(),
            "installed",
            Some(r#"["gobby", "kept"]"#),
            None,
        ),
        (
            PROJECT_ALPHA,
            Some(PROJECT),
            "synthetic-alpha",
            project_alpha().to_string(),
            "project",
            None,
            None,
        ),
        (
            BETA,
            None,
            "synthetic-beta",
            beta().to_string(),
            "custom",
            None,
            None,
        ),
        (
            BROKEN,
            None,
            "synthetic-broken",
            json!({"name": "synthetic-broken", "workflows": "not a mapping"}).to_string(),
            "custom",
            None,
            None,
        ),
        (
            GONE,
            None,
            "synthetic-gone",
            gone().to_string(),
            "custom",
            None,
            Some(GONE_AT),
        ),
        (
            ELSEWHERE,
            Some(OTHER_PROJECT),
            "synthetic-elsewhere",
            elsewhere().to_string(),
            "project",
            None,
            None,
        ),
        (
            NOT_OBJECT,
            None,
            "synthetic-listed",
            json!(["synthetic", "array"]).to_string(),
            "custom",
            None,
            None,
        ),
    ];
    for (id, project, name, definition, source, tags, deleted_at) in rows {
        client
            .execute(
                "INSERT INTO agent_definitions
                     (id, project_id, name, definition_json, source, tags, deleted_at)
                 VALUES ($1::text::uuid, $2::text::uuid, $3, $4::text::jsonb, $5,
                         $6::text::jsonb, $7::text::timestamptz)",
                &[
                    &id,
                    &project,
                    &name,
                    &definition,
                    &source,
                    &tags,
                    &deleted_at,
                ],
            )
            .await
            .expect("seed a definition row");
    }
    let steps = beta_steps();
    client
        .execute(
            "INSERT INTO agent_step_workflows
                 (id, agent_definition_id, steps_json, variables_json, exit_condition)
             VALUES (gen_random_uuid(), $1::text::uuid, $2::text::jsonb, $3::text::jsonb, $4)",
            &[
                &BETA,
                &steps["steps"].to_string(),
                &steps["variables"].to_string(),
                &steps["exit_condition"].as_str(),
            ],
        )
        .await
        .expect("seed beta's step workflow");
}

/// One expected list or get item (`agents.py:146-179`).
fn item(
    stored: &Value,
    is_local: bool,
    source: &str,
    id: &str,
    deleted_at: Option<&str>,
    tags: Value,
    has_template_update: bool,
) -> Value {
    let body = AgentDefinitionBody::validate(stored.clone(), InputMode::IgnoreExtras)
        .expect("a fixture body validates");
    let mut definition = body.document_body();
    definition["is_local"] = json!(is_local);
    let sources = definition.get("sources").cloned().unwrap_or(Value::Null);
    json!({
        "definition": definition,
        "source": source,
        "enabled": true,
        "db_id": id,
        "deleted_at": deleted_at,
        "tags": tags,
        "sources": sources,
        "has_template_update": has_template_update,
    })
}

fn global_alpha_item() -> Value {
    let tags = json!(["gobby", "kept"]);
    item(
        &global_alpha(),
        false,
        "installed",
        GLOBAL_ALPHA,
        None,
        tags,
        false,
    )
}

fn project_alpha_item() -> Value {
    item(
        &project_alpha(),
        true,
        "project",
        PROJECT_ALPHA,
        None,
        Value::Null,
        true,
    )
}

fn beta_item() -> Value {
    item(
        &beta_read(),
        false,
        "custom",
        BETA,
        None,
        Value::Null,
        false,
    )
}

fn gone_item() -> Value {
    item(
        &gone(),
        false,
        "custom",
        GONE,
        Some(GONE_AT),
        Value::Null,
        false,
    )
}

fn elsewhere_item() -> Value {
    item(
        &elsewhere(),
        false,
        "project",
        ELSEWHERE,
        None,
        Value::Null,
        true,
    )
}

fn listing(items: Vec<Value>) -> Value {
    let count = items.len();
    json!({"status": "success", "definitions": items, "count": count})
}

fn found(item: Value) -> Value {
    json!({"status": "success", "definition": item})
}

fn missing(name: &str) -> (u16, Value) {
    (
        404,
        json!({"detail": format!("Agent definition '{name}' not found")}),
    )
}

/// A templates family over [`TEMPLATES`], started over `pool` as the daemon starts it. The
/// family is fresh, so the registered one stays unstarted for the other cases in this binary.
pub(super) async fn started(
    pool: Option<Arc<Pool>>,
    home: &std::path::Path,
) -> &'static TemplatesFamily {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let context = FamilyContext::new(ContextParts {
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: pool,
        config,
        home: home.to_path_buf(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions: ContextExtensions::new(),
    });
    let family: &'static TemplatesFamily = Box::leak(Box::new(TemplatesFamily::with_assets(
        &TEMPLATES,
        cap_patterns,
    )));
    <TemplatesFamily as RouteFamily<FrontDoorState>>::start(family, &context)
        .await
        .expect("the templates family starts");
    family
}

/// A front door with `family` on Native over `backend`.
pub(super) fn door(
    backend: SocketAddr,
    home: &CredentialHome,
    family: &'static TemplatesFamily,
) -> (FrontDoor, FrontDoorState) {
    let state = state(backend)
        .with_credential_home(home.path().to_owned())
        .with_agent_authority(Authority::arc(false) as Arc<dyn AgentAuthority>);
    let routes = BTreeMap::from([(
        gobby_templates::ROUTE_FAMILY.to_owned(),
        RouteBackend::Native,
    )]);
    let families: [&dyn RouteFamily<FrontDoorState>; 1] = [family];
    let table = RouteTable::new(&families, &routes, &state);
    (FrontDoor::new(state.clone(), table), state)
}

/// A break-glass request for `method` on `uri`.
fn operator(method: &Method, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method.clone())
        .uri(uri)
        .header("host", HOST)
        .header("x-gobby-break-glass", BREAK_GLASS)
        .body(Body::empty())
        .expect("a request")
}

/// The status, content type, content disposition and body bytes of an answer.
pub(super) struct Answer {
    pub(super) status: u16,
    pub(super) content_type: Option<String>,
    disposition: Option<String>,
    bytes: Vec<u8>,
}

impl Answer {
    pub(super) async fn of(response: Response<Body>) -> Self {
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .map(|value| value.to_str().expect("an ASCII header").to_owned())
        };
        let status = response.status().as_u16();
        let content_type = header("content-type");
        let disposition = header("content-disposition");
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("response body")
            .to_bytes()
            .to_vec();
        Self {
            status,
            content_type,
            disposition,
            bytes,
        }
    }

    /// The status and body; a body that is not JSON reads as a string.
    pub(super) fn json(&self) -> (u16, Value) {
        let body = serde_json::from_slice(&self.bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&self.bytes).into_owned()));
        (self.status, body)
    }
}

async fn ask(door: &FrontDoor, method: &Method, uri: &str) -> Answer {
    Answer::of(door.handle(operator(method, uri), peer(), false).await).await
}

/// The fixture: a seeded isolated database, a started family over it and its front door.
struct Reads {
    door: FrontDoor,
    state: FrontDoorState,
    family: &'static TemplatesFamily,
    dialed: Arc<std::sync::atomic::AtomicUsize>,
    _home: CredentialHome,
    _database: gobby_test_support::database::RunDatabase,
    _connection: tokio::task::JoinHandle<()>,
}

impl Reads {
    async fn open() -> Option<Self> {
        Self::open_with_malformed_shadow(false).await
    }

    async fn open_with_malformed_shadow(malformed_shadow: bool) -> Option<Self> {
        let database = fixture_database::ready_database()?;
        let (client, connection) = tokio_postgres::connect(database.url(), NoTls)
            .await
            .expect("connect the fixture database");
        let connection = tokio::spawn(async move {
            connection.await.expect("the fixture connection");
        });
        seed(&client).await;
        if malformed_shadow {
            client
                .execute(
                    "INSERT INTO agent_definitions (id, project_id, name, definition_json, source, enabled)
                     VALUES (gen_random_uuid(), $1::text::uuid, 'synthetic-beta',
                             '{\"name\":\"synthetic-beta\",\"workflows\":\"invalid\"}'::jsonb,
                             'project', FALSE)",
                    &[&PROJECT],
                )
                .await
                .expect("seed a disabled malformed project definition shadowing global beta");
        }
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-tpl-agent-reads-test".to_owned(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("fixture pool");
        let home = CredentialHome::new(BREAK_GLASS);
        let family = started(Some(Arc::new(pool)), home.path()).await;
        let (backend, dialed) =
            common::recording_listener(SocketAddr::from(([127, 0, 0, 1], 0))).await;
        let (door, state) = door(backend, &home, family);
        Some(Self {
            door,
            state,
            family,
            dialed,
            _home: home,
            _database: database,
            _connection: connection,
        })
    }

    /// A served read's status and JSON body, which Python answers as `application/json`.
    async fn json(&self, uri: &str) -> (u16, Value) {
        let answer = ask(&self.door, &Method::GET, uri).await;
        assert_eq!(
            answer.content_type.as_deref(),
            Some("application/json"),
            "{uri}: a JSON answer"
        );
        answer.json()
    }
}

#[tokio::test]
async fn agent_definition_list_scopes_projects_deletions_and_filters() {
    let Some(reads) = Reads::open().await else {
        return;
    };
    let all_live = || {
        vec![
            global_alpha_item(),
            project_alpha_item(),
            beta_item(),
            elsewhere_item(),
        ]
    };
    let cases: Vec<(String, Value)> = vec![
        ("/api/agents/definitions".to_owned(), listing(all_live())),
        (
            format!("/api/agents/definitions?project_id={PROJECT}"),
            listing(vec![global_alpha_item(), project_alpha_item(), beta_item()]),
        ),
        (
            format!("/api/agents/definitions?project_id={PROJECT}&include_deleted=true"),
            listing(vec![
                global_alpha_item(),
                project_alpha_item(),
                beta_item(),
                gone_item(),
            ]),
        ),
        (
            "/api/agents/definitions?include_deleted=on".to_owned(),
            listing(vec![
                global_alpha_item(),
                project_alpha_item(),
                beta_item(),
                elsewhere_item(),
                gone_item(),
            ]),
        ),
        (
            "/api/agents/definitions?include_deleted=0".to_owned(),
            listing(all_live()),
        ),
        (
            "/api/agents/definitions?source_filter=catalog".to_owned(),
            listing(vec![global_alpha_item()]),
        ),
        (
            "/api/agents/definitions?source_filter=".to_owned(),
            listing(all_live()),
        ),
        (
            "/api/agents/definitions?surface_filter=persona".to_owned(),
            listing(vec![beta_item()]),
        ),
        (
            "/api/agents/definitions?surface_filter=spawn".to_owned(),
            listing(vec![
                global_alpha_item(),
                project_alpha_item(),
                elsewhere_item(),
            ]),
        ),
    ];
    for (uri, expected) in cases {
        let (status, mut body) = reads.json(&uri).await;
        assert_eq!(status, 200, "{uri}: {body}");
        // Python orders by name alone, so rows of one name keep the database's order between
        // them: check the name order, then compare rows of one name by id.
        let names: Vec<&str> = body["definitions"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item["definition"]["name"].as_str())
                    .collect()
            })
            .unwrap_or_default();
        assert!(names.is_sorted(), "{uri}: listed in name order: {names:?}");
        let mut expected = expected;
        for listed in [&mut body, &mut expected] {
            if let Some(items) = listed["definitions"].as_array_mut() {
                items.sort_by(|a, b| {
                    (a["definition"]["name"].as_str(), a["db_id"].as_str())
                        .cmp(&(b["definition"]["name"].as_str(), b["db_id"].as_str()))
                });
            }
        }
        assert_eq!(body, expected, "{uri}");
    }

    let (status, body) = reads
        .json("/api/agents/definitions?include_deleted=maybe")
        .await;
    assert_eq!(
        (status, body),
        (
            422,
            json!({"detail": [{
                "type": "bool_parsing",
                "loc": ["query", "include_deleted"],
                "msg": "Input should be a valid boolean, unable to interpret input",
                "input": "maybe",
            }]}),
        ),
        "a malformed include_deleted is FastAPI's query validation error",
    );
    let (status, body) = reads
        .json("/api/agents/definitions?project_id=not-a-uuid")
        .await;
    assert_eq!(
        (status, body),
        (500, json!({"detail": INTERNAL})),
        "a project that is not a UUID fails the query as Python's does",
    );
    common::assert_never_dialed(&reads.dialed, QUIET).await;
}

#[tokio::test]
async fn agent_definition_cli_listing_resolves_project_over_global_before_validation() {
    let Some(reads) = Reads::open_with_malformed_shadow(true).await else {
        return;
    };
    let scoped = format!("/api/agents/definitions?resolved=true&project_id={PROJECT}");
    let (status, body) = reads.json(&scoped).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["count"], 1, "{body}");
    assert_eq!(body["definitions"][0]["db_id"], PROJECT_ALPHA);
    assert_eq!(body["definitions"][0]["project_id"], PROJECT);
    assert_eq!(
        body["invalid_definitions"],
        json!(["synthetic-beta", "synthetic-broken", "synthetic-listed"])
    );

    let (status, body) = reads.json(&format!("{scoped}&enabled=true")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["count"], 1, "{body}");
    assert_eq!(body["definitions"][0]["db_id"], PROJECT_ALPHA);
    assert_eq!(
        body["invalid_definitions"],
        json!(["synthetic-broken", "synthetic-listed"])
    );

    let (status, body) = reads.json("/api/agents/definitions?resolved=true").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["count"], 2, "{body}");
    assert_eq!(body["definitions"][0]["db_id"], GLOBAL_ALPHA);
    assert_eq!(body["definitions"][0]["project_id"], Value::Null);
    assert_eq!(body["definitions"][1]["db_id"], BETA);
    assert_eq!(body["definitions"][1]["project_id"], Value::Null);
    assert_eq!(
        body["invalid_definitions"],
        json!(["synthetic-broken", "synthetic-listed"])
    );
    common::assert_never_dialed(&reads.dialed, QUIET).await;
}

#[tokio::test]
async fn agent_definition_get_by_name_shadows_globals_and_reads_step_workflows() {
    let Some(reads) = Reads::open().await else {
        return;
    };
    let cases: Vec<(String, (u16, Value))> = vec![
        (
            "/api/agents/definitions/synthetic-alpha".to_owned(),
            (200, found(global_alpha_item())),
        ),
        (
            format!("/api/agents/definitions/synthetic-alpha?project_id={PROJECT}"),
            (200, found(project_alpha_item())),
        ),
        (
            format!("/api/agents/definitions/synthetic-alpha?project_id={OTHER_PROJECT}"),
            (200, found(global_alpha_item())),
        ),
        (
            "/api/agents/definitions/synthetic-beta".to_owned(),
            (200, found(beta_item())),
        ),
        (
            "/api/agents/definitions/synthetic-elsewhere".to_owned(),
            missing("synthetic-elsewhere"),
        ),
        (
            format!("/api/agents/definitions/synthetic-elsewhere?project_id={OTHER_PROJECT}"),
            (200, found(elsewhere_item())),
        ),
        (
            "/api/agents/definitions/synthetic-gone".to_owned(),
            missing("synthetic-gone"),
        ),
        (
            "/api/agents/definitions/synthetic-absent".to_owned(),
            missing("synthetic-absent"),
        ),
        (
            "/api/agents/definitions/synthetic-broken".to_owned(),
            (200, found(Value::Null)),
        ),
        (
            "/api/agents/definitions/synthetic-listed".to_owned(),
            (200, found(Value::Null)),
        ),
    ];
    for (uri, expected) in cases {
        assert_eq!(reads.json(&uri).await, expected, "{uri}");
    }
    common::assert_never_dialed(&reads.dialed, QUIET).await;
}

#[tokio::test]
async fn agent_definition_export_answers_yaml_with_python_headers() {
    let Some(reads) = Reads::open().await else {
        return;
    };
    let yaml = |stored: &Value| {
        AgentDefinitionBody::validate(stored.clone(), InputMode::IgnoreExtras)
            .expect("a fixture body validates")
            .export_yaml()
            .expect("a fixture body exports")
    };
    let cases = [
        (
            "/api/agents/definitions/synthetic-alpha/export".to_owned(),
            "synthetic-alpha",
            yaml(&global_alpha()),
        ),
        (
            format!("/api/agents/definitions/synthetic-alpha/export?project_id={PROJECT}"),
            "synthetic-alpha",
            yaml(&project_alpha()),
        ),
        (
            "/api/agents/definitions/synthetic-beta/export".to_owned(),
            "synthetic-beta",
            yaml(&beta_read()),
        ),
    ];
    for (uri, name, expected) in cases {
        let answer = ask(&reads.door, &Method::GET, &uri).await;
        assert_eq!(answer.status, 200, "{uri}");
        assert_eq!(
            answer.content_type.as_deref(),
            Some("application/x-yaml"),
            "{uri}: Starlette adds no charset to a non-text media type"
        );
        assert_eq!(
            answer.disposition,
            Some(format!("attachment; filename=\"{name}.yaml\"")),
            "{uri}"
        );
        assert_eq!(
            String::from_utf8(answer.bytes).expect("UTF-8 YAML"),
            expected,
            "{uri}"
        );
    }
    let refusals = [
        (
            "/api/agents/definitions/synthetic-absent/export",
            missing("synthetic-absent"),
        ),
        (
            "/api/agents/definitions/synthetic-gone/export",
            missing("synthetic-gone"),
        ),
        (
            "/api/agents/definitions/synthetic-broken/export",
            (500, json!({"detail": INTERNAL})),
        ),
        (
            "/api/agents/definitions/synthetic-listed/export",
            (500, json!({"detail": INTERNAL})),
        ),
    ];
    for (uri, expected) in refusals {
        assert_eq!(reads.json(uri).await, expected, "{uri}");
    }
    common::assert_never_dialed(&reads.dialed, QUIET).await;
}

#[tokio::test]
async fn started_definition_family_refuses_agents_before_any_read() {
    let Some(reads) = Reads::open().await else {
        return;
    };
    // The gate answers ahead of query validation (approved ruling 2, coordinator message
    // `127311b5`): a malformed query reaches validation only for the operator.
    let reads_paths = [
        "/api/agents/definitions",
        "/api/agents/definitions?include_deleted=maybe",
        "/api/agents/definitions/synthetic-alpha",
        "/api/agents/definitions/synthetic-alpha/export",
    ];
    for path in reads_paths {
        let refusals = [
            (agent(), (403, json!({"detail": DETAIL}))),
            (
                Admission::Unauthenticated,
                refused(401, LOGIN_GUIDANCE, "missing_auth"),
            ),
        ];
        for (admission, expected) in refusals {
            let mut request = Request::builder()
                .method(Method::GET)
                .uri(path)
                .header("host", HOST)
                .body(Body::empty())
                .expect("a request");
            request.extensions_mut().insert(admission);
            let answer = match reads
                .family
                .serve_claim(&reads.state, peer(), request)
                .await
            {
                Err(response) => Answer::of(response).await,
                Ok(_) => panic!("{path}: the family answers every request it claims"),
            };
            assert_eq!(
                answer.json(),
                expected,
                "{path}: a caller that is not the operator is refused before any read"
            );
        }
    }
    common::assert_never_dialed(&reads.dialed, QUIET).await;
}

#[tokio::test]
async fn definition_family_started_without_a_pool_keeps_reads_unwired() {
    let home = CredentialHome::new(BREAK_GLASS);
    let family = started(None, home.path()).await;
    let (backend, dialed) = common::recording_listener(SocketAddr::from(([127, 0, 0, 1], 0))).await;
    let (door, _state) = door(backend, &home, family);
    for uri in [
        "/api/agents/definitions",
        "/api/agents/definitions/synthetic-alpha",
        "/api/agents/definitions/synthetic-alpha/export",
    ] {
        let answer = ask(&door, &Method::GET, uri).await;
        assert_eq!(
            answer.json(),
            refused(503, REQUEST_REJECTED, UNWIRED),
            "{uri}: no pool, no read"
        );
    }
    common::assert_never_dialed(&dialed, QUIET).await;
}
