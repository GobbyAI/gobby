//! PIPE-2 HTTP replay against the recorded Python execution runtime.

mod executor_support;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use chrono::DateTime;
use executor_support::{CALLER, Delivery, Fixture, Log, MACHINE, PROJECT, Runner, Sessions, exit};
use gobby_core::admission::{Admission, AgentClaims, Caller, Confinement};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::RouteFamily;
use gobby_core::write_fence::WriteFence;
use gobby_pipelines::executions::ExecutionStatus;
use gobby_pipelines::executor::{BoxFuture, PipelineLoader, ToolHost};
use gobby_pipelines::http::executions::PipelineExecutions;
use gobby_pipelines::runs::{ChildRun, RunControl, RunHost, RunPorts};
use gobby_pipelines::store::{CreateDefinition, DefinitionSource, PipelineStore};
use serde_json::{Value, json};
use tokio::sync::oneshot;
use uuid::Uuid;

const ROOT: &str = "/api/pipelines";
const SUCCESS: &str = "synthetic-runtime-success";
const APPROVAL: &str = "synthetic-runtime-approval";
const FOREIGN: Uuid = Uuid::from_u128(0x7731_0000_0000_4000_8000_0000_0000_0099);
const OPERATOR: Uuid = Uuid::from_u128(0x7731_0000_0000_4000_8000_0000_0000_0080);

#[path = "execution_http/launch_scope.rs"]
mod launch_scope;

struct Surface {
    fx: Fixture,
    family: PipelineExecutions,
    control: Arc<RunControl>,
    oracle: Value,
    runner: Arc<Runner>,
}

struct StoredLoader(PipelineStore);

impl PipelineLoader for StoredLoader {
    fn load_pipeline<'a>(
        &'a self,
        name: &'a str,
        project: Uuid,
    ) -> BoxFuture<'a, Result<Option<Value>, String>> {
        Box::pin(async move {
            self.0
                .get_by_name(name, Some(project), false)
                .await
                .map(|row| row.map(|row| row.definition_json))
                .map_err(|error| error.to_string())
        })
    }
}

struct NoRunHost;

impl RunHost for NoRunHost {
    fn lineage(&self, id: Uuid) -> BoxFuture<'_, Result<Vec<Uuid>, String>> {
        Box::pin(async move { Ok(vec![id]) })
    }

    fn session_machine(&self, _: Uuid) -> BoxFuture<'_, Result<Option<Uuid>, String>> {
        Box::pin(async { Ok(None) })
    }

    fn child_runs(&self, _: Uuid) -> BoxFuture<'_, Result<Vec<ChildRun>, String>> {
        Box::pin(async { Ok(vec![]) })
    }

    fn kill(&self, _: Uuid) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async { Err("unexpected child agent".into()) })
    }
}

impl Surface {
    fn new() -> Option<Self> {
        Self::with_tools(None)
    }

    fn with_tools(tools: Option<Arc<dyn ToolHost>>) -> Option<Self> {
        let fx = Fixture::new()?;
        fx.sql(&format!(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ('{OPERATOR}', 'operator@example.invalid', 'Test operator', 'unused')"
        ));
        let loader = Arc::new(StoredLoader(PipelineStore::from_shared_pool(fx.pool())));
        let runner = Runner::with(&[
            (
                "synthetic echo synthetic-label",
                exit(0, "synthetic-label", ""),
            ),
            ("synthetic echo http-label", exit(0, "http-label", "")),
            ("synthetic echo approved", exit(0, "approved", "")),
        ]);
        let sessions = Arc::new(Sessions::default());
        let delivery = Arc::new(Delivery {
            log: Arc::new(Log::default()),
        });
        let mut executor = fx
            .executor(runner.clone(), Arc::new(fx.manager()))
            .with_loader(loader.clone())
            .with_sessions(sessions.clone())
            .with_delivery(delivery.clone());
        if let Some(tools) = tools {
            executor = executor.with_tool_host(tools);
        }
        let control = Arc::new(RunControl::new(
            fx.pool(),
            RunPorts {
                machine_id: MACHINE,
                executor,
                loader,
                sessions,
                delivery,
                host: Arc::new(NoRunHost),
            },
        ));
        let family = PipelineExecutions::new(fx.pool(), Arc::clone(&control));
        let oracle = serde_json::from_str(include_str!(
            "../../../tests/contracts/pipeline_execution/runtime.json"
        ))
        .expect("parse the Python execution recording");
        Some(Self {
            fx,
            family,
            control,
            oracle,
            runner,
        })
    }

    fn seed_definition(&self, case: &Value) {
        self.seed_definition_in(case, PROJECT);
    }

    fn seed_definition_in(&self, case: &Value, project: Uuid) {
        let definition = json_text(&case["definition_json"]);
        let store = PipelineStore::from_shared_pool(self.fx.pool());
        self.fx
            .run(store.create(CreateDefinition {
                project_id: Some(project),
                name: definition["name"].as_str().unwrap().to_owned(),
                description: None,
                enabled: true,
                version: "1.0".into(),
                definition_json: definition,
                canvas_json: None,
                source: DefinitionSource::Custom,
                tags: None,
            }))
            .expect("seed recorded pipeline definition");
    }

    fn bind_lease(&self, epoch: i64) {
        let deployment = "synthetic-pipeline-http";
        self.fx.sql(&format!(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ('{deployment}', {epoch}, 'fixture')
             ON CONFLICT (deployment_token) DO UPDATE SET fencing_epoch = {epoch}"
        ));
        self.fx
            .pool()
            .rebind_fence(WriteFence::new(deployment, epoch));
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        admission: Admission,
        body: Body,
    ) -> (StatusCode, Value) {
        let uri = format!("{ROOT}{path}");
        let request = Request::builder()
            .method(method)
            .uri(&uri)
            .header(header::CONTENT_TYPE, "application/json")
            .extension(admission)
            .body(body)
            .unwrap();
        let peer = SocketAddr::from(([127, 0, 0, 1], 41000));
        let response = match self.family.serve_claim(&(), peer, request).await {
            Err(response) => response,
            Ok(request) => panic!(
                "native pipeline family declined {} {}",
                request.method(),
                request.uri()
            ),
        };
        let (parts, body) = response.into_parts();
        let bytes = to_bytes(body, 64 * 1024).await.unwrap();
        assert_eq!(
            parts.headers[header::CONTENT_TYPE],
            "application/json",
            "{uri}"
        );
        (
            parts.status,
            serde_json::from_slice(&bytes).expect("JSON response"),
        )
    }

    fn request(&self, method: Method, path: &str, body: Body) -> (StatusCode, Value) {
        self.fx.run(self.send(method, path, operator(), body))
    }

    fn start(&self, name: &str, inputs: Value) -> (StatusCode, Value) {
        self.request(
            Method::POST,
            "/run",
            Body::from(json!({"name": name, "project_id": PROJECT, "inputs": inputs}).to_string()),
        )
    }

    fn assert_persisted(&self, id: Uuid, expected: &Value) {
        let run = self.fx.execution(id).expect("execution persisted");
        let row = &expected["execution"];
        assert_eq!(run.status.as_str(), row["status"]);
        assert_eq!(run.pipeline_name.as_str(), row["pipeline_name"]);
        assert_eq!(run.project_id, PROJECT);
        assert_eq!(run.completed_at.is_some(), row["completed_at"].is_string());
        assert_eq!(
            run.inputs_json.unwrap_or(Value::Null),
            json_text(&row["inputs_json"])
        );
        assert_eq!(
            run.outputs_json.unwrap_or(Value::Null),
            json_text(&row["outputs_json"])
        );
        let steps = self.fx.steps(id);
        let recorded = expected["steps"].as_array().unwrap();
        assert_eq!(steps.len(), recorded.len());
        for (step, recorded) in steps.iter().zip(recorded) {
            assert_eq!(step.step_id.as_str(), recorded["step_id"]);
            assert_eq!(step.status.as_str(), recorded["status"]);
            assert_eq!(json!(step.error), recorded["error"]);
            assert_eq!(
                step.approval_token.is_some(),
                recorded["approval_token"].is_string()
            );
            assert_eq!(
                step.approved_at.is_some(),
                recorded["approved_at"].is_string()
            );
            assert_eq!(
                step.output_json.as_ref().unwrap_or(&Value::Null),
                &json_text(&recorded["output_json"])
            );
        }
    }
}

fn operator() -> Admission {
    Admission::Admitted(Caller::Browser {
        user_id: OPERATOR.to_string(),
    })
}

fn confined() -> Admission {
    Admission::Admitted(Caller::BrowserConfined(Confinement {
        user_id: "operator".into(),
        project_id: PROJECT.to_string(),
        session_id: None,
        run_id: None,
        expires_at: i64::MAX,
    }))
}

fn json_text(value: &Value) -> Value {
    value
        .as_str()
        .map_or(Value::Null, |text| serde_json::from_str(text).unwrap())
}

fn execution_id(value: &Value) -> Uuid {
    Uuid::parse_str(value["execution_id"].as_str().expect("execution_id")).unwrap()
}

fn replay((status, body): (StatusCode, Value), expected: &Value) {
    assert_eq!(
        u64::from(status.as_u16()),
        expected["status_code"].as_u64().unwrap()
    );
    let mut body = body;
    let mut recorded = expected["body"].clone();
    normalize(&mut body, &mut recorded);
    assert_eq!(body, recorded);
}

fn normalize(actual: &mut Value, expected: &mut Value) {
    match (&mut *actual, &mut *expected) {
        (Value::Object(fields), Value::Object(recorded)) => {
            for (key, value) in fields {
                if let Some(recorded) = recorded.get_mut(key) {
                    if key.ends_with("_json") && value.is_string() && recorded.is_string() {
                        *value = json_text(value);
                        *recorded = json_text(recorded);
                    } else {
                        normalize(value, recorded);
                    }
                }
            }
        }
        (Value::Array(items), Value::Array(recorded)) => {
            for (value, recorded) in items.iter_mut().zip(recorded) {
                normalize(value, recorded);
            }
        }
        (value, Value::String(marker)) if marker.starts_with("<id-") => {
            Uuid::parse_str(value.as_str().expect("UUID string")).expect("valid UUID");
            *value = json!(marker);
        }
        (value, Value::String(marker)) if marker.starts_with("<step-row-") => {
            assert!(value.as_i64().is_some_and(|id| id > 0));
            *value = json!(marker);
        }
        (Value::String(value), Value::String(marker)) if marker == "<timestamp>" => {
            DateTime::parse_from_rfc3339(value).expect("RFC 3339 timestamp");
            value.clone_from(marker);
        }
        (Value::String(value), Value::String(marker)) if marker.starts_with("<approval-") => {
            assert!(!value.is_empty());
            value.clone_from(marker);
        }
        _ => {}
    }
}

#[test]
fn execution_http_run_list_search_and_detail_replay_recorded_success() {
    let Some(surface) = Surface::new() else {
        return;
    };
    let case = &surface.oracle["success"];
    surface.seed_definition(&case["http_database"]["execution"]);
    let (status, reply) = surface.start(SUCCESS, json!({"label": "synthetic-label"}));
    assert_eq!(status, StatusCode::OK);
    let first = execution_id(&reply);
    let response = surface.start(SUCCESS, json!({"label": "http-label"}));
    let second = execution_id(&response.1);
    assert_ne!(first, second);
    replay(response, &case["http_run"]);

    let list = format!("/executions?project_id={PROJECT}&pipeline_name={SUCCESS}");
    let search = format!("/executions/search?project_id={PROJECT}&q={SUCCESS}");
    let detail = surface.request(Method::GET, &format!("/{second}"), Body::empty());
    assert_eq!(detail.1["id"], second.to_string());
    replay(detail, &case["http_detail"]);
    for (path, key) in [(&list, "http_list"), (&search, "http_search")] {
        let response = surface.request(Method::GET, path, Body::empty());
        assert_eq!(response.1["executions"][0]["id"], second.to_string());
        assert_eq!(response.1["executions"][1]["id"], first.to_string());
        replay(response, &case[key]);
    }
    for path in [list, search] {
        let (status, page) = surface.request(
            Method::GET,
            &format!("{path}&limit=1&offset=1"),
            Body::empty(),
        );
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page["total"], 2);
        assert_eq!(page["limit"], 1);
        assert_eq!(page["offset"], 1);
        assert_eq!(page["executions"].as_array().unwrap().len(), 1);
        assert_eq!(page["executions"][0]["id"], first.to_string());
    }
    surface.assert_persisted(second, &case["http_database"]);
    assert_eq!(surface.fx.execution_count(), 2);
}

#[test]
fn dropping_run_request_during_insert_still_dispatches_the_run() {
    let Some(surface) = Surface::new() else {
        return;
    };
    let case = &surface.oracle["success"]["http_database"];
    surface.seed_definition(&case["execution"]);
    surface
        .fx
        .sql("BEGIN; LOCK TABLE pipeline_executions IN SHARE MODE");
    let family = surface.family.clone();
    let request = Request::post(format!("{ROOT}/run"))
        .header(header::CONTENT_TYPE, "application/json")
        .extension(operator())
        .body(Body::from(
            json!({"name": SUCCESS, "project_id": PROJECT,
            "inputs": {"label": "http-label"}})
            .to_string(),
        ))
        .unwrap();
    let waiter = surface
        .fx
        .spawn(async move { family.answer(request).await });
    let mut ticks = surface
        .fx
        .run(async { tokio::time::interval(Duration::from_millis(25)) });
    let limit = Instant::now() + Duration::from_secs(8);
    loop {
        let blocked: bool = surface
            .fx
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE NOT granted
             AND relation = 'pipeline_executions'::regclass
             AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                &[],
            )
            .get(0);
        if blocked {
            break;
        }
        assert!(
            !waiter.is_finished() && Instant::now() < limit,
            "run must reach the held insert"
        );
        surface.fx.run(ticks.tick());
    }
    waiter.abort();
    assert!(
        surface
            .fx
            .run(waiter)
            .expect_err("request dropped")
            .is_cancelled()
    );
    surface.fx.sql("COMMIT");
    let limit = Instant::now() + Duration::from_secs(8);
    let id = loop {
        if let Some(run) = surface.fx.executions().first()
            && run.status == ExecutionStatus::Completed
        {
            break run.id;
        }
        assert!(
            Instant::now() < limit,
            "owned request must dispatch and complete the run"
        );
        surface.fx.run(ticks.tick());
    };
    surface.assert_persisted(id, case);
}

#[test]
fn run_body_wait_keeps_the_ingress_lease() {
    let Some(surface) = Surface::new() else {
        return;
    };
    let case = &surface.oracle["success"]["http_database"];
    surface.seed_definition(&case["execution"]);
    let pool = surface.fx.pool();
    surface.bind_lease(1);
    let (entered, waiting) = oneshot::channel();
    let (finish, body_ready) = oneshot::channel();
    let payload = json!({"name": SUCCESS, "project_id": PROJECT,
        "inputs": {"label": "http-label"}})
    .to_string();
    let old_body = payload.clone();
    let body = Body::from_stream(futures_util::stream::once(async move {
        entered.send(()).expect("request began polling its body");
        body_ready.await.map(|()| old_body)
    }));
    let family = surface.family.clone();
    let request = Request::post(format!("{ROOT}/run"))
        .header(header::CONTENT_TYPE, "application/json")
        .extension(operator())
        .body(body)
        .unwrap();
    let old = surface.fx.spawn(
        pool.capture_fence()
            .scope(async move { family.answer(request).await.status() }),
    );
    surface
        .fx
        .run(async { tokio::time::timeout(Duration::from_secs(8), waiting).await })
        .expect("old request reaches its body wait")
        .expect("body waiting signal");
    surface.bind_lease(2);
    finish.send(()).expect("release old body");
    let refused = surface
        .fx
        .run(async { tokio::time::timeout(Duration::from_secs(8), old).await })
        .expect("old request settled")
        .expect("old request returned HTTP status");
    assert_eq!(refused, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(surface.fx.execution_count(), 0);
    assert!(surface.runner.commands().is_empty());

    let reply = surface.fx.run(pool.capture_fence().scope(surface.send(
        Method::POST,
        "/run",
        operator(),
        Body::from(payload),
    )));
    replay(reply.clone(), &surface.oracle["success"]["http_run"]);
    surface.assert_persisted(execution_id(&reply.1), case);
    assert_eq!(surface.runner.commands(), vec!["synthetic echo http-label"]);
}

#[test]
fn approval_continuation_keeps_the_lease_that_consumed_the_token() {
    let Some(surface) = Surface::new() else {
        return;
    };
    let case = &surface.oracle["approvals"]["http_approve"];
    surface.seed_definition(&case["waiting_database"]["execution"]);
    surface.bind_lease(1);
    let (id, token) = approval(&surface, "approve");
    surface.fx.sql(&format!(
        "UPDATE pipeline_executions SET definition_json = NULL WHERE id = '{id}'"
    ));
    surface
        .fx
        .sql("BEGIN; LOCK TABLE pipeline_definitions IN ACCESS EXCLUSIVE MODE");
    let family = surface.family.clone();
    let request = Request::post(format!("{ROOT}/approve/{token}"))
        .extension(operator())
        .body(Body::empty())
        .unwrap();
    let pending = surface.fx.spawn(
        surface
            .fx
            .pool()
            .capture_fence()
            .scope(async move { family.answer(request).await.status() }),
    );
    let limit = Instant::now() + Duration::from_secs(8);
    let mut ticks = surface
        .fx
        .run(async { tokio::time::interval(Duration::from_millis(25)) });
    loop {
        let blocked: bool = surface
            .fx
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE NOT granted
             AND relation = 'pipeline_definitions'::regclass
             AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                &[],
            )
            .get(0);
        if blocked {
            break;
        }
        assert!(
            !pending.is_finished() && Instant::now() < limit,
            "approval reached the legacy loader"
        );
        surface.fx.run(ticks.tick());
    }
    let before = (surface.fx.execution(id), surface.fx.steps(id));
    assert!(before.1[0].approved_at.is_some());
    assert!(before.1[0].approval_token.is_none());
    surface.bind_lease(2);
    surface.fx.sql("COMMIT");
    let refused = surface
        .fx
        .run(async { tokio::time::timeout(Duration::from_secs(8), pending).await })
        .expect("approval settled")
        .expect("approval returned HTTP status");
    assert_eq!((surface.fx.execution(id), surface.fx.steps(id)), before);
    assert!(surface.runner.commands().is_empty());
    assert_eq!(refused, StatusCode::INTERNAL_SERVER_ERROR);

    let pool = surface.fx.pool();
    replay(
        surface.fx.run(pool.capture_fence().scope(surface.send(
            Method::POST,
            &format!("/approve/{token}"),
            operator(),
            Body::empty(),
        ))),
        &case["reused_token"],
    );
    assert_eq!((surface.fx.execution(id), surface.fx.steps(id)), before);
    assert!(surface.runner.commands().is_empty());

    let (fresh_id, fresh_token) = approval(&surface, "approve");
    replay(
        surface.fx.run(pool.capture_fence().scope(surface.send(
            Method::POST,
            &format!("/approve/{fresh_token}"),
            operator(),
            Body::empty(),
        ))),
        &case["decision"],
    );
    surface.assert_persisted(fresh_id, &case["decided_database"]);
    assert_eq!(surface.runner.commands(), vec!["synthetic echo approved"]);
}

fn approval(surface: &Surface, decision: &str) -> (Uuid, String) {
    let case = &surface.oracle["approvals"][format!("http_{decision}")];
    let reply = surface.start(APPROVAL, json!({}));
    let id = execution_id(&reply.1);
    let token = reply.1["token"]
        .as_str()
        .expect("approval token")
        .to_owned();
    replay(reply, &case["run"]);
    surface.assert_persisted(id, &case["waiting_database"]);
    (id, token)
}

#[test]
fn execution_http_approve_uses_the_project_of_each_waiting_run() {
    let Some(surface) = Surface::new() else {
        return;
    };
    assert_eq!(
        http_decision_projects(&surface, "approve"),
        [PROJECT, FOREIGN]
    );
}

#[test]
fn execution_http_reject_uses_the_project_of_each_waiting_run() {
    let Some(surface) = Surface::new() else {
        return;
    };
    assert_eq!(
        http_decision_projects(&surface, "reject"),
        [PROJECT, FOREIGN]
    );
}

fn http_decision_projects(surface: &Surface, decision: &str) -> [Uuid; 2] {
    surface.fx.sql(&format!(
        "INSERT INTO projects (id, name) VALUES ('{FOREIGN}', 'second execution project')"
    ));
    surface.seed_definition(
        &surface.oracle["approvals"]["http_approve"]["waiting_database"]["execution"],
    );

    [PROJECT, FOREIGN].map(|project| {
        let expected = &surface.oracle["approvals"][format!("http_{decision}")];
        if project != PROJECT {
            surface.seed_definition_in(&expected["waiting_database"]["execution"], project);
        }
        let reply = surface.request(
            Method::POST,
            "/run",
            Body::from(json!({"name": APPROVAL, "project_id": project}).to_string()),
        );
        let id = execution_id(&reply.1);
        let token = reply.1["token"]
            .as_str()
            .expect("approval token")
            .to_owned();
        replay(reply, &expected["run"]);
        let store = surface.fx.store_for(Some(project));
        let path = format!("/{decision}/{token}");
        let before = (
            surface.fx.run(store.get_execution(id)).unwrap(),
            surface.fx.run(store.get_steps_for_execution(id)).unwrap(),
        );
        let confined_request = surface.send(Method::POST, &path, confined(), Body::empty());
        let refused = surface.fx.run(confined_request);
        assert_eq!(refused.0, StatusCode::FORBIDDEN);
        let missing_path = format!("/{decision}/unknown-token");
        let missing_request = surface.send(Method::POST, &missing_path, confined(), Body::empty());
        assert_eq!(refused, surface.fx.run(missing_request));
        assert_eq!(
            (
                surface.fx.run(store.get_execution(id)).unwrap(),
                surface.fx.run(store.get_steps_for_execution(id)).unwrap(),
            ),
            before
        );

        let reply = surface.request(Method::POST, &path, Body::empty());
        assert_eq!(reply.0, StatusCode::OK, "{decision} in project {project}");
        replay(reply, &expected["decision"]);
        let row = surface.fx.run(store.get_execution(id)).unwrap().unwrap();
        assert_eq!(
            row.status.as_str(),
            expected["decided_database"]["execution"]["status"]
        );
        assert!(
            surface
                .fx
                .run(store.get_step_by_approval_token(&token))
                .unwrap()
                .is_none()
        );
        row.project_id
    })
}

#[test]
fn execution_http_approve_and_reject_replay_recorded_decisions_and_reuse() {
    let Some(surface) = Surface::new() else {
        return;
    };
    let cases = &surface.oracle["approvals"];
    surface.seed_definition(&cases["http_approve"]["waiting_database"]["execution"]);
    for decision in ["approve", "reject"] {
        let case = &cases[format!("http_{decision}")];
        let (id, token) = approval(&surface, decision);
        let path = format!("/{decision}/{token}");
        replay(
            surface.request(Method::POST, &path, Body::empty()),
            &case["decision"],
        );
        surface.assert_persisted(id, &case["decided_database"]);
        let before = (surface.fx.execution(id), surface.fx.steps(id));
        replay(
            surface.request(Method::POST, &path, Body::empty()),
            &case["reused_token"],
        );
        replay(
            surface.request(
                Method::POST,
                &format!("/{decision}/unknown-token"),
                Body::empty(),
            ),
            &case["reused_token"],
        );
        assert_eq!((surface.fx.execution(id), surface.fx.steps(id)), before);
        surface.assert_persisted(id, &case["reused_database"]);
    }
}

#[test]
fn execution_http_concurrent_approvals_have_one_effect() {
    let Some(surface) = Surface::new() else {
        return;
    };
    let case = &surface.oracle["approvals"]["http_approve"];
    surface.seed_definition(&case["waiting_database"]["execution"]);
    let (id, token) = approval(&surface, "approve");
    let path = format!("/approve/{token}");
    let (first, second) = surface.fx.run(async {
        tokio::join!(
            surface.send(Method::POST, &path, operator(), Body::empty()),
            surface.send(Method::POST, &path, operator(), Body::empty()),
        )
    });
    let (won, lost) = if first.0 == StatusCode::OK {
        (first, second)
    } else {
        (second, first)
    };
    replay(won, &case["decision"]);
    replay(lost, &case["reused_token"]);
    surface.assert_persisted(id, &case["decided_database"]);
    assert_eq!(surface.fx.execution_count(), 1);
}

#[test]
fn execution_http_rejects_invalid_requests_without_creating_runs() {
    let Some(surface) = Surface::new() else {
        return;
    };
    let cases = [
        (
            Method::GET,
            "/executions?limit=0",
            Body::empty(),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            Method::GET,
            "/executions?status=broken",
            Body::empty(),
            StatusCode::BAD_REQUEST,
        ),
        (
            Method::GET,
            "/executions/search?q=%20",
            Body::empty(),
            StatusCode::BAD_REQUEST,
        ),
        (
            Method::GET,
            "/executions/search?q=x&offset=-1",
            Body::empty(),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            Method::GET,
            "/ad4188cb-83e0-4770-83a9-4085a8a4ab40",
            Body::empty(),
            StatusCode::NOT_FOUND,
        ),
        (
            Method::POST,
            "/run",
            Body::from("{"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            Method::POST,
            "/run",
            Body::from(json!({"name": "unknown", "project_id": PROJECT}).to_string()),
            StatusCode::NOT_FOUND,
        ),
        (
            Method::POST,
            "/run",
            Body::from(vec![b' '; 16 * 1024 * 1024 + 1]),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
    ];
    for (method, path, body, expected) in cases {
        let (status, message) = surface.request(method, path, body);
        assert_eq!(status, expected, "{path}: {message}");
    }
    assert_eq!(surface.fx.execution_count(), 0);
}

#[test]
fn execution_http_expired_decisions_preserve_settled_rows() {
    let Some(surface) = Surface::new() else {
        return;
    };
    let case = &surface.oracle["approvals"];
    surface.seed_definition(&case["http_approve"]["waiting_database"]["execution"]);
    let refusals = ["approve", "reject"].map(|decision| {
        let recorded = &case[format!("http_{decision}")];
        let (_, used) = approval(&surface, decision);
        let path = format!("/{decision}/{used}");
        replay(
            surface.request(Method::POST, &path, Body::empty()),
            &recorded["decision"],
        );
        let reused = surface.request(Method::POST, &path, Body::empty());
        let unknown = surface.request(
            Method::POST,
            &format!("/{decision}/unknown-token"),
            Body::empty(),
        );
        assert_eq!(reused, unknown);
        replay(unknown.clone(), &recorded["reused_token"]);
        (decision, unknown)
    });
    let (id, token) = approval(&surface, "approve");
    let step = surface.fx.steps(id)[0].id;
    surface.fx.sql(&format!(
        "UPDATE step_executions
            SET started_at = statement_timestamp() - interval '1 hour'
          WHERE id = {step}"
    ));
    let before = (surface.fx.execution(id), surface.fx.steps(id));
    for (decision, refusal) in &refusals {
        assert_eq!(
            surface.request(Method::POST, &format!("/{decision}/{token}"), Body::empty()),
            *refusal,
        );
        assert_eq!((surface.fx.execution(id), surface.fx.steps(id)), before);
    }
    surface
        .fx
        .run(surface.fx.store().expire_approval_timeout(step, id))
        .expect("settle the expired approval before testing its token");
    surface.assert_persisted(id, &surface.oracle["approval_expiry"]["expired_database"]);
    let before = (surface.fx.execution(id), surface.fx.steps(id));
    for (decision, refusal) in refusals {
        assert_eq!(
            surface.request(Method::POST, &format!("/{decision}/{token}"), Body::empty()),
            refusal,
        );
        assert_eq!((surface.fx.execution(id), surface.fx.steps(id)), before);
    }
}

#[test]
fn execution_http_claims_the_six_execution_routes() {
    let Some(surface) = Surface::new() else {
        return;
    };
    let family: &dyn RouteFamily<()> = &surface.family;
    assert_eq!(family.default_backend(), RouteBackend::Proxy);
    let mut missing = Vec::new();
    for (method, suffix) in [
        (Method::GET, "/executions"),
        (Method::GET, "/executions/search"),
        (Method::GET, "/ad4188cb-83e0-4770-83a9-4085a8a4ab40"),
        (Method::POST, "/run"),
        (Method::POST, "/approve/synthetic-token"),
        (Method::POST, "/reject/synthetic-token"),
    ] {
        let (parts, ()) = Request::builder()
            .method(method)
            .uri(format!("{ROOT}{suffix}"))
            .body(())
            .unwrap()
            .into_parts();
        if !family.claims(&parts) {
            missing.push(format!("{} {}", parts.method, parts.uri));
        }
    }
    assert!(
        missing.is_empty(),
        "unclaimed execution routes: {missing:?}"
    );
}

#[test]
fn execution_http_admission_confines_reads_and_denies_mutations() {
    let Some(surface) = Surface::new() else {
        return;
    };
    surface.fx.sql(&format!(
        "INSERT INTO projects (id, name) VALUES ('{FOREIGN}', 'foreign')"
    ));
    let foreign = surface.fx.seed_run(FOREIGN, SUCCESS, None, &json!({}));
    let local = surface.fx.seed_execution(SUCCESS, ExecutionStatus::Running);
    let (status, list) =
        surface
            .fx
            .run(surface.send(Method::GET, "/executions", confined(), Body::empty()));
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["total"], 1);
    assert_eq!(list["executions"][0]["id"], local.to_string());
    let agent = Admission::Admitted(Caller::Agent(AgentClaims {
        kind: "session".into(),
        session_id: CALLER.to_string(),
        project_id: PROJECT.to_string(),
        machine_id: "synthetic-machine".into(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    }));

    for (method, path, admission, expected) in [
        (
            Method::GET,
            format!("/{foreign}"),
            confined(),
            StatusCode::NOT_FOUND,
        ),
        (
            Method::GET,
            format!("/executions/search?q=x&project_id={FOREIGN}"),
            confined(),
            StatusCode::FORBIDDEN,
        ),
        (
            Method::POST,
            "/run".into(),
            confined(),
            StatusCode::FORBIDDEN,
        ),
        (
            Method::GET,
            format!("/{local}"),
            Admission::Unauthenticated,
            StatusCode::UNAUTHORIZED,
        ),
        (
            Method::GET,
            format!("/{local}"),
            agent,
            StatusCode::UNAUTHORIZED,
        ),
        (
            Method::POST,
            "/reject/unknown".into(),
            Admission::Unauthenticated,
            StatusCode::UNAUTHORIZED,
        ),
    ] {
        let (status, body) = surface
            .fx
            .run(surface.send(method, &path, admission, Body::empty()));
        assert_eq!(status, expected, "{path}: {body}");
    }
    assert_eq!(surface.fx.execution_count(), 2);
}

#[test]
fn execution_http_confined_browser_cannot_decide_with_valid_local_token() {
    let Some(surface) = Surface::new() else {
        return;
    };
    let case = &surface.oracle["approvals"]["http_approve"];
    surface.seed_definition(&case["waiting_database"]["execution"]);
    let (id, token) = approval(&surface, "approve");
    let before = (surface.fx.execution(id), surface.fx.steps(id));
    for decision in ["approve", "reject"] {
        let path = format!("/{decision}/{token}");
        let valid = surface
            .fx
            .run(surface.send(Method::POST, &path, confined(), Body::empty()));
        let unknown = surface.fx.run(surface.send(
            Method::POST,
            &format!("/{decision}/unknown-token"),
            confined(),
            Body::empty(),
        ));
        assert_eq!(valid.0, StatusCode::FORBIDDEN, "{decision}");
        assert_eq!(valid, unknown, "{decision}");
        assert_eq!((surface.fx.execution(id), surface.fx.steps(id)), before);
    }
}
