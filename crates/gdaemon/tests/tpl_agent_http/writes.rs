//! The write routes of the agent-definition family on a started family: create
//! (`agents.py:281-348`), delete (`:442-456`), restore (`:458-470`) and import of a bundled
//! template (`:836-880`), over the rows Python's `AgentDefinitionManager` writes
//! (`storage/definitions/agents.py:493-540,641-718`).
//!
//! The break-glass operator reaches each route through the front door on Native, and no
//! request is forwarded. Each case pins the answer and the stored row Python goes on reading:
//! the body text, `source`, `tags`, `enabled_pinned`, the timestamps, and one advance of the
//! `agents` definition revision per accepted write. The answers and the stored body text come
//! from the recorded catalog cases (`tests/contracts/v3/catalog_tpl_http_agents_*.json`).
//!
//! Python defects kept for parity (coordinator `da8f3346`): a restore whose name a live row
//! holds answers 500, and a definition id that is not a UUID answers 500. A caller that is not
//! the operator is refused before any body is read (approved ruling 2, widened in `57cb245d`).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request};
use gobby_core::admission::{Admission, LOGIN_GUIDANCE, REQUEST_REJECTED};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use gobby_daemon::front_door::FrontDoor;
use serde_json::{Value, json};
use tokio_postgres::{Client, NoTls};

use super::reads::{Answer, INTERNAL, QUIET, door, started};
use super::{DETAIL, HOST, PROJECT, UNWIRED, agent, peer, refused};
use crate::admission_local::{BREAK_GLASS, CredentialHome};
use crate::{common, fixture_database};

#[path = "writes/edits.rs"]
mod edits;
#[path = "writes/patches.rs"]
mod patches;
#[path = "writes/regexes.rs"]
mod regexes;
#[path = "writes/requests.rs"]
mod requests;
#[path = "writes/steps.rs"]
mod steps;
#[path = "writes/strings.rs"]
mod strings;

const DEFINITIONS: &str = "/api/agents/definitions";

/// The recorded `create_ok` body text (`catalog_tpl_http_agents_create_ok.json`): Python's
/// `json.dumps` of the stored body in the database's key order.
const CREATED_JSON: &str = "{\"name\": \"synthetic-tpl-ag-created\", \"model\": null, \"enabled\": true, \"network\": \"none\", \"prompts\": {\"agent\": \"Synthetic agent prompt.\", \"persona\": null}, \"reviews\": [], \"sources\": null, \"timeout\": 0.0, \"version\": null, \"api_base\": null, \"provider\": \"inherit\", \"surfaces\": [\"spawn\"], \"api_token\": null, \"fallbacks\": [], \"workflows\": {\"rules\": [], \"pipeline\": null, \"variables\": {}, \"skill_format\": null, \"rule_selectors\": {\"exclude\": [], \"include\": [\"tag:default\"]}, \"skill_selectors\": null, \"variable_selectors\": null}, \"base_branch\": \"inherit\", \"description\": \"Synthetic.\", \"capabilities\": [], \"blocked_tools\": [], \"checkout_mode\": \"inherit\", \"execution_mode\": \"one_shot\", \"fallback_agent\": null, \"task_categories\": [], \"task_land_scope\": {\"categories\": null, \"task_types\": null, \"assigned_only\": false, \"own_claim_only\": false}, \"idle_ttl_seconds\": null, \"reasoning_effort\": null, \"spawnable_agents\": [], \"task_claim_scope\": {\"categories\": null, \"task_types\": null, \"assigned_only\": false, \"own_claim_only\": false}, \"task_close_scope\": {\"categories\": null, \"task_types\": null, \"assigned_only\": false, \"own_claim_only\": false}, \"blocked_mcp_tools\": [], \"operator_messaging\": false, \"reasoning_required\": null, \"supplemental_review\": false, \"communications_admin\": false, \"persistent_workspace\": false, \"send_message_targets\": [\"parent\"], \"spawner_capabilities\": [], \"resumable_team_agents\": [], \"implementation_domains\": [], \"task_attestation_kinds\": {}, \"task_attestation_scope\": {\"categories\": null, \"task_types\": null, \"assigned_only\": false, \"own_claim_only\": false}, \"task_attestation_writes\": [], \"prewarm_pre_commit_store\": true, \"respect_task_protections\": false, \"monitor_report_recipients\": [], \"read_all_agent_workspaces\": false, \"message_sender_capabilities\": [], \"direct_integration_commit_paths\": []}";

/// The recorded `restore_ok` body text (`catalog_tpl_http_agents_restore_ok.json`).
const RESTORED_JSON: &str = "{\"name\": \"synthetic-tpl-ag-restore\", \"enabled\": true, \"prompts\": {\"agent\": \"Synthetic agent prompt.\"}, \"workflows\": {\"rule_selectors\": {\"exclude\": [], \"include\": [\"name:synthetic-tpl-*\"]}}}";

/// The stored body the recorded seeds write (`seeds/catalog_tpl_http_agents_*.sql`).
fn seeded_body(name: &str) -> String {
    format!(
        "{{\"name\": \"{name}\", \"prompts\": {{\"agent\": \"Synthetic agent prompt.\"}}, \
         \"workflows\": {{\"rule_selectors\": {{\"include\": [\"name:synthetic-tpl-*\"], \
         \"exclude\": []}}}}, \"enabled\": true}}"
    )
}

/// The stored text of [`seeded_body`], in the database's key order: the recorded
/// [`RESTORED_JSON`] under `name`.
fn stored_body(name: &str) -> String {
    RESTORED_JSON.replace("synthetic-tpl-ag-restore", name)
}

/// Python's `to_dict` key order (`storage/definitions/agents.py:285-300`).
const ROW_KEYS: [&str; 13] = [
    "id",
    "project_id",
    "name",
    "description",
    "enabled",
    "enabled_pinned",
    "definition_json",
    "source",
    "tags",
    "created_at",
    "updated_at",
    "deleted_at",
    "step_workflow_id",
];

const TAKEN: &str = "28b206e1-2c81-56cb-901a-26d66f8b24da";
const RESTORABLE: &str = "f315efd5-6c5a-51ab-952b-4fa021a4b890";
const LIVE: &str = "72000000-0000-4000-8000-000000000001";
const TWIN_LIVE: &str = "72000000-0000-4000-8000-000000000002";
const TWIN_GONE: &str = "72000000-0000-4000-8000-000000000003";
const WIDENED_GONE: &str = "72000000-0000-4000-8000-000000000004";
const ABSENT: &str = "c828903d-0bee-5e38-b0f3-09457c83fcdd";
const SEEDED_AT: &str = "2026-01-01T00:00:00+00:00";

/// A started family over a fresh fixture database, and a client to seed and read it.
struct Writes {
    door: FrontDoor,
    dialed: Arc<std::sync::atomic::AtomicUsize>,
    client: Client,
    _home: CredentialHome,
    _database: gobby_test_support::database::RunDatabase,
    _connection: tokio::task::JoinHandle<()>,
}

impl Writes {
    async fn open() -> Option<Self> {
        let database = fixture_database::ready_database()?;
        let (client, connection) = tokio_postgres::connect(database.url(), NoTls)
            .await
            .expect("connect the fixture database");
        let connection = tokio::spawn(async move {
            connection.await.expect("the fixture connection");
        });
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'synthetic write project')",
                &[&PROJECT],
            )
            .await
            .expect("seed the project");
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-tpl-agent-writes-test".to_owned(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("fixture pool");
        let home = CredentialHome::new(BREAK_GLASS);
        let family = started(Some(Arc::new(pool)), home.path()).await;
        let (backend, dialed) =
            common::recording_listener(SocketAddr::from(([127, 0, 0, 1], 0))).await;
        let (door, _state) = door(backend, &home, family);
        Some(Self {
            door,
            dialed,
            client,
            _home: home,
            _database: database,
            _connection: connection,
        })
    }

    /// Seeds one agent row as the recorded seeds do.
    async fn seed(&self, id: &str, name: &str, body: &str, tags: &str, deleted: bool) {
        self.client
            .execute(
                "INSERT INTO agent_definitions (id, project_id, name, description, enabled, source,
                     tags, deleted_at, created_at, updated_at, definition_json)
                 VALUES ($1::text::uuid, NULL, $2, 'Synthetic seeded row.', true, 'installed',
                     $3::text::jsonb,
                     CASE WHEN $4 THEN '2026-01-01T00:00:00Z'::timestamptz END,
                     '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', $5::text::jsonb)",
                &[&id, &name, &tags, &deleted, &body],
            )
            .await
            .expect("seed an agent row");
    }

    /// The operator's `method` on `uri`, with `body` as JSON when given.
    async fn send(&self, method: &Method, uri: &str, body: Option<&str>) -> Answer {
        let mut request = Request::builder()
            .method(method.clone())
            .uri(uri)
            .header("host", HOST)
            .header("x-gobby-break-glass", BREAK_GLASS);
        if body.is_some() {
            request = request.header("content-type", "application/json");
        }
        let request = request
            .body(body.map_or_else(Body::empty, |body| Body::from(body.to_owned())))
            .expect("a request");
        Answer::of(self.door.handle(request, peer(), false).await).await
    }

    /// The `agents` definition revision; zero before the first write.
    async fn revision(&self) -> i64 {
        self.client
            .query_one(
                "SELECT COALESCE((SELECT revision::bigint FROM definition_revisions
                                  WHERE domain = 'agents'), 0)",
                &[],
            )
            .await
            .expect("read the agents revision")
            .get(0)
    }

    /// The stored row Python reads back, by id.
    async fn row(&self, id: &str) -> Stored {
        let row = self
            .client
            .query_one(
                "SELECT project_id::text, name, source, tags::text, enabled, enabled_pinned,
                        definition_json::text, deleted_at IS NOT NULL,
                        deleted_at IS NOT DISTINCT FROM updated_at,
                        updated_at > '2026-01-01T00:00:00Z'::timestamptz
                   FROM agent_definitions WHERE id = $1::text::uuid",
                &[&id],
            )
            .await
            .expect("read the stored row");
        Stored {
            project_id: row.get(0),
            name: row.get(1),
            source: row.get(2),
            tags: row
                .get::<_, Option<String>>(3)
                .map(|tags| serde_json::from_str(&tags).expect("stored tags are JSON")),
            enabled: row.get(4),
            enabled_pinned: row.get(5),
            body: row.get(6),
            deleted: row.get(7),
            deleted_at_is_updated_at: row.get(8),
            touched: row.get(9),
        }
    }
}

#[derive(Debug, PartialEq)]
struct Stored {
    project_id: Option<String>,
    name: String,
    source: String,
    tags: Option<Value>,
    enabled: bool,
    enabled_pinned: bool,
    body: String,
    deleted: bool,
    deleted_at_is_updated_at: bool,
    touched: bool,
}

/// The answer's definition, after checking Python's key order and the shape of its id and
/// timestamps.
fn definition(body: &Value) -> &serde_json::Map<String, Value> {
    assert_eq!(body["status"], "success", "{body}");
    let definition = body["definition"].as_object().expect("a definition object");
    let keys: Vec<&str> = definition.keys().map(String::as_str).collect();
    assert_eq!(keys, ROW_KEYS, "Python's to_dict key order");
    let id = definition["id"].as_str().expect("a string id");
    assert!(uuid::Uuid::parse_str(id).is_ok(), "{id}: a UUID id");
    for key in ["created_at", "updated_at"] {
        let at = definition[key].as_str().expect("a timestamp");
        assert!(
            chrono::DateTime::parse_from_rfc3339(at).is_ok() && at.ends_with("+00:00"),
            "{key} {at}: Python's UTC isoformat"
        );
    }
    definition
}

/// The answer's definition without its generated id and timestamps.
fn settled(definition: &serde_json::Map<String, Value>) -> Value {
    let mut settled = definition.clone();
    for key in ["id", "created_at", "updated_at"] {
        settled.remove(key);
    }
    Value::Object(settled)
}

/// The recorded `create_ok` body with the fields a bundled template sets in place of the
/// created ones. A template's empty `rule_selectors` takes the selector defaults.
fn imported_body(name: &str, description: &str, sources: Value) -> Value {
    let mut body: Value = serde_json::from_str(CREATED_JSON).expect("the recorded body");
    body["name"] = json!(name);
    body["description"] = json!(description);
    body["sources"] = sources;
    body["workflows"]["rule_selectors"] = json!({"include": ["*"], "exclude": []});
    body
}

fn detail(status: u16, detail: &str) -> (u16, Value) {
    (status, json!({"detail": detail}))
}

fn internal() -> (u16, Value) {
    detail(500, INTERNAL)
}

/// One refusal row: the request, the row whose deletion it must leave alone (if any), and
/// Python's answer.
type Refusal = (
    Method,
    String,
    Option<String>,
    Option<&'static str>,
    (u16, Value),
);

/// One observed or expected outcome: the request, its status and body, the `agents` revision
/// after it, and whether the watched row is deleted.
type Outcome = (String, u16, Value, i64, Option<bool>);

impl Writes {
    /// Sends every row in order and returns what each did beside what Python does: the
    /// answer, no revision advance, and the watched row still deleted.
    async fn refusals(&self, rows: Vec<Refusal>) -> (Vec<Outcome>, Vec<Outcome>) {
        let before = self.revision().await;
        let mut observed = Vec::new();
        let mut expected = Vec::new();
        for (method, uri, body, watched, (status, answer)) in rows {
            let label = format!("{method} {uri}");
            let (seen_status, seen) = self.send(&method, &uri, body.as_deref()).await.json();
            let deleted = match watched {
                Some(id) => Some(self.row(id).await.deleted),
                None => None,
            };
            observed.push((
                label.clone(),
                seen_status,
                seen,
                self.revision().await,
                deleted,
            ));
            expected.push((label, status, answer, before, watched.map(|_| true)));
        }
        (observed, expected)
    }
}

fn post(uri: String, body: &str) -> (Method, String, Option<String>) {
    (Method::POST, uri, Some(body.to_owned()))
}

#[tokio::test]
async fn agent_definition_create_stores_python_rows() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    writes
        .seed(
            TAKEN,
            "synthetic-tpl-ag-taken",
            &seeded_body("synthetic-tpl-ag-taken"),
            r#"["synthetic"]"#,
            false,
        )
        .await;
    let before = writes.revision().await;

    // The recorded create_ok case.
    let answer = writes
        .send(
            &Method::POST,
            DEFINITIONS,
            Some(r#"{"name": "synthetic-tpl-ag-created", "description": "Synthetic.", "prompts": {"agent": "Synthetic agent prompt."}}"#),
        )
        .await;
    assert_eq!(answer.status, 200, "create: {:?}", answer.json());
    assert_eq!(answer.content_type.as_deref(), Some("application/json"));
    let (_, body) = answer.json();
    let created = definition(&body);
    assert_eq!(
        created["created_at"], created["updated_at"],
        "one write time"
    );
    assert_eq!(
        settled(created),
        json!({
            "project_id": null,
            "name": "synthetic-tpl-ag-created",
            "description": "Synthetic.",
            "enabled": true,
            "enabled_pinned": false,
            "definition_json": CREATED_JSON,
            "source": "installed",
            "tags": null,
            "deleted_at": null,
            "step_workflow_id": null,
        })
    );
    let id = created["id"].as_str().expect("an id");
    assert_eq!(
        writes.row(id).await,
        Stored {
            project_id: None,
            name: "synthetic-tpl-ag-created".to_owned(),
            source: "installed".to_owned(),
            tags: None,
            enabled: true,
            enabled_pinned: false,
            body: CREATED_JSON.to_owned(),
            deleted: false,
            deleted_at_is_updated_at: false,
            touched: true,
        },
        "the stored row Python reads"
    );
    assert_eq!(
        writes.revision().await,
        before + 1,
        "one revision per create"
    );

    // A project row may share a global row's name; the request's tags lose the sync marker.
    let answer = writes
        .send(
            &Method::POST,
            DEFINITIONS,
            Some(&format!(
                r#"{{"name": "synthetic-tpl-ag-taken", "project_id": "{PROJECT}", "tags": ["synthetic", "gobby"], "prompts": {{"agent": "Synthetic agent prompt."}}}}"#
            )),
        )
        .await;
    let (status, body) = answer.json();
    assert_eq!(status, 200, "a project create beside a global row: {body}");
    let scoped = definition(&body);
    assert_eq!(scoped["project_id"], PROJECT);
    assert_eq!(scoped["tags"], json!(["synthetic"]));
    let stored = writes.row(scoped["id"].as_str().expect("an id")).await;
    assert_eq!(stored.project_id.as_deref(), Some(PROJECT));
    assert_eq!(stored.tags, Some(json!(["synthetic"])));
    assert_eq!(writes.revision().await, before + 2);
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

#[tokio::test]
async fn agent_definition_create_refusals_answer_as_python() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    writes
        .seed(
            TAKEN,
            "synthetic-tpl-ag-taken",
            &seeded_body("synthetic-tpl-ag-taken"),
            r#"["synthetic"]"#,
            false,
        )
        .await;
    writes
        .client
        .execute(
            "INSERT INTO agent_definitions (id, project_id, name, definition_json, source)
             VALUES ($1::text::uuid, $2::text::uuid, 'synthetic-tpl-ag-scoped', $3::text::jsonb,
                     'installed')",
            &[&LIVE, &PROJECT, &seeded_body("synthetic-tpl-ag-scoped")],
        )
        .await
        .expect("seed a project row");
    let rows: Vec<Refusal> = [
        // The recorded create_conflict case.
        (
            post(
                DEFINITIONS.to_owned(),
                r#"{"name": "synthetic-tpl-ag-taken", "prompts": {"agent": "Synthetic agent prompt."}, "workflows": {"rule_selectors": {"include": ["name:synthetic-tpl-*"], "exclude": []}}}"#,
            ),
            detail(
                409,
                "Agent definition 'synthetic-tpl-ag-taken' already exists in global",
            ),
        ),
        (
            post(
                DEFINITIONS.to_owned(),
                &format!(
                    r#"{{"name": "synthetic-tpl-ag-scoped", "project_id": "{PROJECT}", "prompts": {{"agent": "Synthetic agent prompt."}}}}"#
                ),
            ),
            detail(
                409,
                &format!(
                    "Agent definition 'synthetic-tpl-ag-scoped' already exists in project {PROJECT}"
                ),
            ),
        ),
        // The recorded create_unknown_field case.
        (
            post(
                DEFINITIONS.to_owned(),
                r#"{"name": "synthetic-tpl-ag-extra", "synthetic_field": true}"#,
            ),
            (
                422,
                json!({"detail": [{
                    "type": "extra_forbidden",
                    "loc": ["body", "synthetic_field"],
                    "msg": "Extra inputs are not permitted",
                    "input": true,
                }]}),
            ),
        ),
    ]
    .into_iter()
    .map(|((method, uri, body), answer)| (method, uri, body, None, answer))
    .collect();
    let (observed, expected) = writes.refusals(rows).await;
    assert_eq!(observed, expected, "create refusals");
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

#[tokio::test]
async fn agent_definition_delete_soft_deletes_and_clears_the_orphan_marker() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    writes
        .seed(
            LIVE,
            "synthetic-tpl-ag-live",
            &seeded_body("synthetic-tpl-ag-live"),
            r#"["synthetic", "sync-orphan"]"#,
            false,
        )
        .await;
    let before = writes.revision().await;

    let answer = writes
        .send(&Method::DELETE, &format!("{DEFINITIONS}/{LIVE}"), None)
        .await;
    assert_eq!(answer.status, 200, "delete: {:?}", answer.json());
    assert_eq!(
        answer.json(),
        (200, json!({"status": "success", "deleted": true}))
    );
    let stored = writes.row(LIVE).await;
    assert!(stored.deleted && stored.deleted_at_is_updated_at && stored.touched);
    assert_eq!(
        stored.tags,
        Some(json!(["synthetic"])),
        "a deliberate delete clears the orphan marker"
    );
    assert_eq!(
        stored.body,
        stored_body("synthetic-tpl-ag-live"),
        "the body is untouched"
    );
    assert_eq!(writes.revision().await, before + 1);
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

#[tokio::test]
async fn agent_definition_delete_refusals_answer_as_python() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    writes
        .seed(
            TWIN_GONE,
            "synthetic-tpl-ag-gone",
            &seeded_body("synthetic-tpl-ag-gone"),
            r#"["synthetic"]"#,
            true,
        )
        .await;
    let rows: Vec<Refusal> = vec![
        (
            Method::DELETE,
            format!("{DEFINITIONS}/{TWIN_GONE}"),
            None,
            Some(TWIN_GONE),
            detail(404, "Definition not found"),
        ),
        // The recorded delete_missing case.
        (
            Method::DELETE,
            format!("{DEFINITIONS}/{ABSENT}"),
            None,
            None,
            detail(404, "Definition not found"),
        ),
        (
            Method::DELETE,
            format!("{DEFINITIONS}/not-a-uuid"),
            None,
            None,
            internal(),
        ),
    ];
    let (observed, expected) = writes.refusals(rows).await;
    assert_eq!(observed, expected, "delete refusals");
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

#[tokio::test]
async fn agent_definition_restore_revives_deleted_rows() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    // The recorded restore_ok seed.
    writes
        .seed(
            RESTORABLE,
            "synthetic-tpl-ag-restore",
            &seeded_body("synthetic-tpl-ag-restore"),
            r#"["synthetic"]"#,
            true,
        )
        .await;
    let before = writes.revision().await;

    let answer = writes
        .send(
            &Method::POST,
            &format!("{DEFINITIONS}/{RESTORABLE}/restore"),
            None,
        )
        .await;
    assert_eq!(answer.status, 200, "restore: {:?}", answer.json());
    let (_, body) = answer.json();
    let restored = definition(&body);
    assert_eq!(restored["id"], RESTORABLE);
    assert_eq!(restored["created_at"], SEEDED_AT);
    assert_ne!(
        restored["updated_at"], SEEDED_AT,
        "a restore touches the row"
    );
    assert_eq!(
        settled(restored),
        json!({
            "project_id": null,
            "name": "synthetic-tpl-ag-restore",
            "description": "Synthetic seeded row.",
            "enabled": true,
            "enabled_pinned": false,
            "definition_json": RESTORED_JSON,
            "source": "installed",
            "tags": ["synthetic"],
            "deleted_at": null,
            "step_workflow_id": null,
        })
    );
    let stored = writes.row(RESTORABLE).await;
    assert!(!stored.deleted && stored.touched);
    assert_eq!(
        stored.tags,
        Some(json!(["synthetic"])),
        "tags are untouched"
    );
    assert_eq!(writes.revision().await, before + 1);
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

#[tokio::test]
async fn agent_definition_restore_refusals_keep_python_status_codes() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    writes
        .seed(
            LIVE,
            "synthetic-tpl-ag-live",
            &seeded_body("synthetic-tpl-ag-live"),
            r#"["synthetic"]"#,
            false,
        )
        .await;
    writes
        .seed(
            TWIN_LIVE,
            "synthetic-tpl-ag-twin",
            &seeded_body("synthetic-tpl-ag-twin"),
            r#"["synthetic"]"#,
            false,
        )
        .await;
    writes
        .seed(
            TWIN_GONE,
            "synthetic-tpl-ag-twin",
            &seeded_body("synthetic-tpl-ag-twin"),
            r#"["synthetic"]"#,
            true,
        )
        .await;
    writes
        .seed(
            WIDENED_GONE,
            "synthetic-tpl-ag-widened",
            r#"{"name": "synthetic-tpl-ag-widened", "network": "trusted", "prompts": {"agent": "Synthetic agent prompt."}}"#,
            r#"["synthetic"]"#,
            true,
        )
        .await;
    let restore = |id: &str| format!("{DEFINITIONS}/{id}/restore");
    let rows: Vec<Refusal> = vec![
        // The recorded restore_missing case.
        (
            Method::POST,
            restore(ABSENT),
            None,
            None,
            detail(
                404,
                &format!("Agent definition {ABSENT} not found or not deleted"),
            ),
        ),
        (
            Method::POST,
            restore(LIVE),
            None,
            None,
            detail(
                404,
                &format!("Agent definition {LIVE} not found or not deleted"),
            ),
        ),
        // Python's name conflict falls outside the route's 404 tuple (`agents.py:466-470`).
        (
            Method::POST,
            restore(TWIN_GONE),
            None,
            Some(TWIN_GONE),
            internal(),
        ),
        (
            Method::POST,
            restore(WIDENED_GONE),
            None,
            Some(WIDENED_GONE),
            detail(404, "network is sync-owned"),
        ),
        (Method::POST, restore("not-a-uuid"), None, None, internal()),
    ];
    let (observed, expected) = writes.refusals(rows).await;
    assert_eq!(observed, expected, "restore refusals");
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

#[tokio::test]
async fn agent_definition_import_copies_embedded_templates_into_rows() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    let before = writes.revision().await;
    // A template is found by its file stem and named by its declared name.
    let imports = [
        (
            "synthetic-alpha".to_owned(),
            None,
            "synthetic-alpha",
            imported_body("synthetic-alpha", "global alpha", json!(["catalog"])),
        ),
        (
            format!("synthetic-renamed?project_id={PROJECT}"),
            Some(PROJECT),
            "synthetic-elsewhere",
            imported_body("synthetic-elsewhere", "drifted", Value::Null),
        ),
    ];
    for (offset, (path, project_id, name, expected)) in (1..).zip(imports) {
        let uri = format!("{DEFINITIONS}/import/{path}");
        let answer = writes.send(&Method::POST, &uri, None).await;
        assert_eq!(answer.status, 200, "{uri}: {:?}", answer.json());
        let (_, body) = answer.json();
        let imported = definition(&body);
        assert_eq!(imported["name"], name, "{uri}");
        assert_eq!(imported["project_id"], json!(project_id), "{uri}");
        assert_eq!(imported["source"], "installed", "{uri}");
        assert_eq!(imported["tags"], Value::Null, "{uri}");
        assert_eq!(imported["enabled_pinned"], false, "{uri}");
        let text = imported["definition_json"].as_str().expect("body text");
        let stored = writes.row(imported["id"].as_str().expect("an id")).await;
        assert_eq!(
            stored.body, text,
            "{uri}: the answer is the stored body's text"
        );
        assert_eq!(
            serde_json::from_str::<Value>(text).expect("JSON body text"),
            expected,
            "{uri}"
        );
        assert_eq!(writes.revision().await, before + offset, "{uri}");
    }
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

#[tokio::test]
async fn agent_definition_import_refusals_answer_as_python() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    writes
        .seed(
            LIVE,
            "synthetic-alpha",
            &seeded_body("synthetic-alpha"),
            r#"["synthetic"]"#,
            false,
        )
        .await;
    let import = |path: &str| format!("{DEFINITIONS}/import/{path}");
    let rows: Vec<Refusal> = [
        (
            import("synthetic-alpha"),
            detail(
                409,
                "Agent definition 'synthetic-alpha' already exists in global",
            ),
        ),
        // The recorded import_missing case.
        (
            import("synthetic-tpl-absent"),
            detail(
                404,
                "File-based agent definition 'synthetic-tpl-absent' not found",
            ),
        ),
        (
            import("synthetic-widened"),
            detail(400, "network is sync-owned"),
        ),
        (import("synthetic-scalar"), internal()),
        (
            import("-synthetic"),
            detail(400, "Invalid agent definition name"),
        ),
        (
            import("synthetic.alpha"),
            detail(400, "Invalid agent definition name"),
        ),
        (
            import("synthetic-renamed?project_id=not-a-uuid"),
            internal(),
        ),
    ]
    .into_iter()
    .map(|(uri, answer)| (Method::POST, uri, None, None, answer))
    .collect();
    let (observed, expected) = writes.refusals(rows).await;
    assert_eq!(observed, expected, "import refusals");
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

/// Born passing: the gate already refuses every caller that is not the operator before any
/// body is read (approved ruling 2, widened in `57cb245d`), and a family with no pool keeps
/// the write routes unwired.
#[tokio::test]
async fn definition_writes_refuse_non_operators_before_bodies_and_stay_unwired_without_a_pool() {
    let home = CredentialHome::new(BREAK_GLASS);
    let family = started(None, home.path()).await;
    let (backend, dialed) = common::recording_listener(SocketAddr::from(([127, 0, 0, 1], 0))).await;
    let (door, state) = door(backend, &home, family);
    let writes = [
        (
            Method::POST,
            DEFINITIONS.to_owned(),
            "{\"synthetic_field\": true}",
        ),
        (Method::POST, DEFINITIONS.to_owned(), "not json"),
        (Method::PUT, format!("{DEFINITIONS}/{LIVE}"), "not json"),
        (
            Method::PATCH,
            format!("{DEFINITIONS}/{LIVE}/rules"),
            "not json",
        ),
        (
            Method::PATCH,
            format!("{DEFINITIONS}/{LIVE}/rule-selectors"),
            "not json",
        ),
        (
            Method::PATCH,
            format!("{DEFINITIONS}/{LIVE}/variables"),
            "not json",
        ),
        (Method::DELETE, format!("{DEFINITIONS}/{LIVE}"), ""),
        (Method::POST, format!("{DEFINITIONS}/{LIVE}/restore"), ""),
        (
            Method::POST,
            format!("{DEFINITIONS}/import/synthetic-alpha"),
            "",
        ),
    ];
    for (method, uri, body) in &writes {
        let refusals = [
            (agent(), (403, json!({"detail": DETAIL}))),
            (
                Admission::Unauthenticated,
                refused(401, LOGIN_GUIDANCE, "missing_auth"),
            ),
        ];
        for (admission, expected) in refusals {
            let mut request = Request::builder()
                .method(method.clone())
                .uri(uri)
                .header("host", HOST)
                .header("content-type", "application/json")
                .body(Body::from(*body))
                .expect("a request");
            request.extensions_mut().insert(admission);
            let answer = match family.serve_claim(&state, peer(), request).await {
                Err(response) => Answer::of(response).await,
                Ok(_) => panic!("{method} {uri}: the family answers every request it claims"),
            };
            assert_eq!(
                answer.json(),
                expected,
                "{method} {uri}: refused before the body"
            );
        }
        let request = Request::builder()
            .method(method.clone())
            .uri(uri)
            .header("host", HOST)
            .header("x-gobby-break-glass", BREAK_GLASS)
            .header("content-type", "application/json")
            .body(Body::from(*body))
            .expect("a request");
        assert_eq!(
            Answer::of(door.handle(request, peer(), false).await)
                .await
                .json(),
            refused(503, REQUEST_REJECTED, UNWIRED),
            "{method} {uri}: no pool, no write"
        );
    }
    common::assert_never_dialed(&dialed, QUIET).await;
}
