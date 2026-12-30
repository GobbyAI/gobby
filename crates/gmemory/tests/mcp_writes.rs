//! Memory write tools against recorded Python results, and the verified scope that holds them.

use super::{connect_readwrite_without_grant, context, database, execute, pool};
use gobby_core::{
    mcp::{LauncherScope, ToolCaller, ToolContext},
    route_family::RouteFamily,
};
use gobby_memory::{MemoryFamily, MemoryWritePolicy};
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};

const SESSION: &str = "5e55a0f1-0000-4000-8000-000000000001";
const OTHER_SESSION: &str = "5e55a0f1-0000-4000-8000-000000000002";
const USER: &str = "5e55a0f1-0000-4000-8000-0000000000a1";
const MACHINE: &str = "5e55a0f1-0000-4000-8000-0000000000b1";
const ABSENT_PROJECT: &str = "5e55a0f1-0000-4000-8000-0000000000c1";
const CREATE_PROJECT: &str = "515bebc4-c777-57ff-98c7-9b3a7c684404";
const MOVE_PROJECT: &str = "8d32352c-c16a-5959-a7e4-907fe2f7732f";
const MOVE_PEER: &str = "ed1cad9c-f7cb-58d4-abef-8ccea4e5bd92";
const MOVE_MEMORY: &str = "73009324-d042-5204-9eb4-79969b61e394";
const OWNER_PROJECT: &str = "5e55a0f1-0000-4000-8000-0000000000d1";
const CALLER_PROJECT: &str = "5e55a0f1-0000-4000-8000-0000000000d2";
const FOREIGN_MEMORY: &str = "5e55a0f1-0000-4000-8000-0000000000e1";

macro_rules! corpus {
    ($name:literal) => {
        include_str!(concat!(
            "../../../tests/contracts/v3/memory_mcp_",
            $name,
            ".json"
        ))
    };
}

macro_rules! seed {
    ($name:literal) => {
        include_str!(concat!(
            "../../../tests/contracts/v3/seeds/memory_mcp_",
            $name,
            ".sql"
        ))
    };
}

/// The recorded credential: a session bearer whose verified claims name the case project.
fn session_caller(project: &str) -> ToolContext {
    ToolContext {
        session_id: Some(SESSION.into()),
        project_id: Some(project.into()),
        caller: Some(ToolCaller::Session {
            session_id: SESSION.into(),
            user_id: Some(USER.into()),
            project_id: project.into(),
        }),
        ..ToolContext::default()
    }
}

/// An unconfined operator key. Python's tools never branch on the caller class, so its
/// parity with the recorded session case is inferred from Python's code path.
fn api_key_caller(project: &str) -> ToolContext {
    ToolContext {
        project_id: Some(project.into()),
        caller: Some(ToolCaller::ApiKey {
            user_id: USER.into(),
        }),
        ..ToolContext::default()
    }
}

async fn started(db: &RunDatabase) -> MemoryFamily {
    let family = MemoryFamily::record_fixture();
    RouteFamily::<()>::start(&family, &context(pool(db.url())))
        .await
        .unwrap();
    family
}

async fn call(family: &MemoryFamily, tool: &str, caller: &ToolContext, arguments: Value) -> Value {
    family
        .write_tool_fixture(tool, caller, arguments)
        .await
        .expect("bound write tool")
}

/// Replay one recorded case and return the native reply beside the recorded one.
async fn replay(
    family: &MemoryFamily,
    caller: &ToolContext,
    fixture: &str,
    redacted: bool,
) -> (Value, Value, String) {
    let fixture: Value = serde_json::from_str(fixture).unwrap();
    let invocation = &fixture["invocation"];
    let mut actual = call(
        family,
        invocation["tool"].as_str().unwrap(),
        caller,
        invocation["arguments"].clone(),
    )
    .await;
    let mut expected = fixture["response"].clone();
    if let Some(fields) = expected.as_object_mut().unwrap().remove("result") {
        expected
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
    }
    if let Some(normalizers) = fixture["normalizers"].as_object() {
        for pointer in normalizers.keys() {
            let reply_pointer = pointer
                .strip_prefix("/response/result")
                .or_else(|| pointer.strip_prefix("/response"))
                .unwrap();
            let recorded = expected.pointer(reply_pointer).unwrap().clone();
            let native = actual.pointer_mut(reply_pointer).unwrap_or_else(|| {
                panic!("{} lacks {reply_pointer}", fixture["name"]);
            });
            assert!(native.is_string(), "{reply_pointer} is a timestamp");
            *native = recorded;
        }
    }
    if redacted {
        assert_eq!(expected["success"], false);
        expected["error"] = json!("Internal server error");
    }
    (
        actual,
        expected,
        fixture["name"].as_str().unwrap().to_owned(),
    )
}

async fn memory_rows(db: &RunDatabase) -> Vec<Value> {
    let url = db.url().to_owned();
    tokio::task::spawn_blocking(move || {
        connect_readwrite_without_grant(&url)
            .unwrap()
            .query("SELECT to_jsonb(m)::text FROM memories m ORDER BY id", &[])
            .unwrap()
            .iter()
            .map(|row| serde_json::from_str(row.get::<_, &str>(0)).unwrap())
            .collect()
    })
    .await
    .unwrap()
}

async fn projection_change_count(db: &RunDatabase) -> i64 {
    let url = db.url().to_owned();
    tokio::task::spawn_blocking(move || {
        connect_readwrite_without_grant(&url)
            .unwrap()
            .query_one("SELECT count(*) FROM embedding_projection_changes", &[])
            .unwrap()
            .get(0)
    })
    .await
    .unwrap()
}

/// One row per project; idx_projects_active_name makes each active name unique.
fn projects(ids: &[&str]) -> String {
    let rows: Vec<String> = ids
        .iter()
        .map(|id| format!("('{id}','memory write case {id}')"))
        .collect();
    format!("INSERT INTO projects (id,name) VALUES {};", rows.join(","))
}

fn calling_session(source: &str) -> String {
    format!(
        "INSERT INTO users (id,email,name,password_hash) \
             VALUES ('{USER}','writer@example.test','writer','writer'); \
         INSERT INTO machines (id,hostname,owner_user_id) VALUES ('{MACHINE}','writer-host','{USER}'); \
         INSERT INTO sessions (id,external_id,machine_id,source,project_id) \
             VALUES ('{SESSION}','writer-session','{MACHINE}','{source}','{CREATE_PROJECT}');"
    )
}

#[tokio::test]
async fn write_tools_match_python() {
    let db = std::sync::Arc::new(database(false).await);
    execute(
        &db,
        [
            projects(&[
                ABSENT_PROJECT,
                "022fb328-aa03-5dcd-87e3-92ad7b370828",
                "08f89d2a-9e0c-59af-bce7-adb8cf04f2e0",
                "0f63619c-858f-5ad3-b6ae-363bf6a625ae",
                "d65aec4a-09d8-5958-840d-e134805650e9",
                "6a04c00a-e9d6-5916-889b-d9fad00351e6",
                MOVE_PROJECT,
                MOVE_PEER,
            ]),
            seed!("update_memory_ok").into(),
            seed!("delete_memory_ok").into(),
            seed!("restore_memory_ok").into(),
            seed!("promote_memory_to_global_ok").into(),
            seed!("demote_memory_from_global_ok").into(),
            seed!("move_memory_ok").into(),
        ]
        .join("\n"),
    )
    .await;
    // The recorder's vector store answered, so its replies clear vector_needs_reindex; this
    // family reaches the same fake Qdrant and embedding endpoint the HTTP write tests use.
    let (context, _transport) = super::writes::vector_projection_context(&db).await;
    let family = MemoryFamily::record_fixture();
    RouteFamily::<()>::start(&family, &context).await.unwrap();
    for (project, fixture) in [
        (
            "022fb328-aa03-5dcd-87e3-92ad7b370828",
            corpus!("update_memory_ok"),
        ),
        (
            "08f89d2a-9e0c-59af-bce7-adb8cf04f2e0",
            corpus!("delete_memory_ok"),
        ),
        (
            "0f63619c-858f-5ad3-b6ae-363bf6a625ae",
            corpus!("restore_memory_ok"),
        ),
        (
            "d65aec4a-09d8-5958-840d-e134805650e9",
            corpus!("promote_memory_to_global_ok"),
        ),
        (
            "6a04c00a-e9d6-5916-889b-d9fad00351e6",
            corpus!("demote_memory_from_global_ok"),
        ),
        (ABSENT_PROJECT, corpus!("update_memory_absent")),
        (ABSENT_PROJECT, corpus!("delete_memory_absent")),
        (ABSENT_PROJECT, corpus!("restore_memory_absent")),
        (ABSENT_PROJECT, corpus!("promote_memory_to_global_absent")),
        (ABSENT_PROJECT, corpus!("demote_memory_from_global_missing")),
        (ABSENT_PROJECT, corpus!("move_memory_absent")),
        (MOVE_PROJECT, corpus!("move_memory_ok")),
        (ABSENT_PROJECT, corpus!("create_memory_blank_rationale")),
    ] {
        let (actual, expected, name) =
            replay(&family, &session_caller(project), fixture, false).await;
        assert_eq!(actual, expected, "{name}");
    }
}

#[tokio::test]
async fn write_tools_create_derives_provenance_like_python() {
    let db = database(false).await;
    execute(
        &db,
        format!(
            "{}\n{}",
            projects(&[CREATE_PROJECT]),
            calling_session("claude")
        ),
    )
    .await;
    let family = started(&db).await;
    let (actual, expected, name) = replay(
        &family,
        &session_caller(CREATE_PROJECT),
        corpus!("create_memory_ok"),
        false,
    )
    .await;
    assert_eq!(actual, expected, "{name}");
    let rows = memory_rows(&db).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["source_session_id"], SESSION);
    assert_eq!(rows[0]["source_type"], "agent");
    assert_eq!(rows[0]["created_by_agent"], "claude");
}

#[tokio::test]
async fn write_tools_faults_are_redacted() {
    let db = database(false).await;
    execute(
        &db,
        [
            projects(&[
                "b6f4b842-20b9-5de8-8450-1d5569385a86",
                "8e14e72e-5f2e-5336-ada1-65d29e8a3e5f",
                "bc6f642c-b276-5f06-80dc-338cd17249ca",
                "0496c5fb-df7f-58d6-a942-073aff5be9f3",
                "033e270d-6c9e-58b6-a4f1-cb56e9e8bd1b",
                "ee4b153d-a45d-51fe-bdfa-1896c399c1b6",
                "589bd79c-316a-56be-aba6-d38fed36683e",
                "1bfadf53-0c16-5e30-82ff-4919068ddc25",
            ]),
            seed!("create_memory_internal_error").into(),
            seed!("update_memory_internal_error").into(),
            seed!("delete_memory_internal_error").into(),
            seed!("restore_memory_internal_error").into(),
            seed!("promote_memory_to_global_internal_error").into(),
            seed!("demote_memory_from_global_internal_error").into(),
            seed!("move_memory_internal_error").into(),
        ]
        .join("\n"),
    )
    .await;
    let family = started(&db).await;
    for (caller, fixture) in [
        (
            session_caller("b6f4b842-20b9-5de8-8450-1d5569385a86"),
            corpus!("create_memory_internal_error"),
        ),
        (
            session_caller("8e14e72e-5f2e-5336-ada1-65d29e8a3e5f"),
            corpus!("update_memory_internal_error"),
        ),
        (
            session_caller("bc6f642c-b276-5f06-80dc-338cd17249ca"),
            corpus!("delete_memory_internal_error"),
        ),
        (
            session_caller("0496c5fb-df7f-58d6-a942-073aff5be9f3"),
            corpus!("restore_memory_internal_error"),
        ),
        (
            session_caller("033e270d-6c9e-58b6-a4f1-cb56e9e8bd1b"),
            corpus!("promote_memory_to_global_internal_error"),
        ),
        (
            session_caller("ee4b153d-a45d-51fe-bdfa-1896c399c1b6"),
            corpus!("demote_memory_from_global_internal_error"),
        ),
        (
            api_key_caller("589bd79c-316a-56be-aba6-d38fed36683e"),
            corpus!("move_memory_internal_error"),
        ),
    ] {
        let before = memory_rows(&db).await;
        let (actual, expected, name) = replay(&family, &caller, fixture, true).await;
        assert_eq!(actual, expected, "{name}");
        assert_eq!(memory_rows(&db).await, before, "{name} left no effect");
    }
}

fn foreign_memory() -> String {
    format!(
        "{} INSERT INTO memories (id,project_id,is_global,memory_type,content,source_type,tags, \
             rationale,created_at,updated_at,deleted_at,dream_action) \
         VALUES ('{FOREIGN_MEMORY}','{OWNER_PROJECT}',true,'fact','Owned by another project.', \
             'user','[]'::jsonb,'Scope probe.','2026-01-01 00:00:00+00','2026-01-01 00:00:00+00', \
             NULL,NULL);",
        projects(&[OWNER_PROJECT, CALLER_PROJECT])
    )
}

#[tokio::test]
async fn write_scope_hides_other_project_rows() {
    let db = database(false).await;
    execute(&db, foreign_memory()).await;
    let family = started(&db).await;
    let before = memory_rows(&db).await;
    let caller = session_caller(CALLER_PROJECT);
    for (tool, arguments) in [
        (
            "update_memory",
            json!({"memory_id":FOREIGN_MEMORY,"tags":["probe"]}),
        ),
        ("delete_memory", json!({"memory_id":FOREIGN_MEMORY})),
        ("restore_memory", json!({"memory_id":FOREIGN_MEMORY})),
        (
            "promote_memory_to_global",
            json!({"memory_id":FOREIGN_MEMORY}),
        ),
        (
            "demote_memory_from_global",
            json!({"memory_id":FOREIGN_MEMORY}),
        ),
        (
            "move_memory",
            json!({"memory_id":FOREIGN_MEMORY,"new_project_id":CALLER_PROJECT}),
        ),
    ] {
        assert_eq!(
            call(&family, tool, &caller, arguments).await,
            json!({"success":false,"error":format!("Memory {FOREIGN_MEMORY} not found")}),
            "{tool}"
        );
        assert_eq!(memory_rows(&db).await, before, "{tool} left no effect");
    }
}

#[tokio::test]
async fn session_moves_its_own_memory_to_another_existing_project() {
    let db = database(false).await;
    execute(
        &db,
        format!(
            "{}\n{}",
            projects(&[MOVE_PROJECT, MOVE_PEER]),
            seed!("move_memory_ok")
        ),
    )
    .await;
    let family = started(&db).await;
    let caller = session_caller(MOVE_PROJECT);
    let before = memory_rows(&db).await;
    let changes = projection_change_count(&db).await;
    let absent = call(
        &family,
        "move_memory",
        &caller,
        json!({"memory_id":MOVE_MEMORY,"new_project_id":ABSENT_PROJECT}),
    )
    .await;
    assert_eq!(
        absent,
        json!({"success":false,"error":format!("Project {ABSENT_PROJECT} not found")})
    );
    assert_eq!(memory_rows(&db).await, before);
    assert_eq!(projection_change_count(&db).await, changes);

    let reply = call(
        &family,
        "move_memory",
        &caller,
        json!({"memory_id":MOVE_MEMORY,"new_project_id":MOVE_PEER}),
    )
    .await;
    assert_eq!(reply["success"], true, "{reply}");
    assert_eq!(reply["memory"]["project_id"], MOVE_PEER);
    // No vector store answers here, so the mark the move commits stays visible.
    let moved = memory_rows(&db).await;
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0]["id"], MOVE_MEMORY);
    assert_eq!(moved[0]["content"], before[0]["content"]);
    assert_eq!(moved[0]["project_id"], MOVE_PEER);
    assert_eq!(moved[0]["vector_needs_reindex"], true);
    assert_eq!(projection_change_count(&db).await, changes + 1);
}

#[tokio::test]
async fn write_scope_refuses_forged_provenance() {
    let db = database(false).await;
    execute(
        &db,
        format!(
            "{}\n{}",
            projects(&[CREATE_PROJECT]),
            calling_session("claude")
        ),
    )
    .await;
    let family = started(&db).await;
    let caller = session_caller(CREATE_PROJECT);
    let base = json!({"content":"Forged provenance probe.","rationale":"Scope probe."});
    for (field, value, error) in [
        (
            "session_id",
            OTHER_SESSION,
            "session_id does not name the calling session",
        ),
        (
            "created_by_agent",
            "another-agent",
            "created_by_agent does not name the calling agent",
        ),
    ] {
        let mut arguments = base.clone();
        arguments[field] = json!(value);
        assert_eq!(
            call(&family, "create_memory", &caller, arguments).await,
            json!({"success":false,"error":error}),
            "{field}"
        );
        assert!(memory_rows(&db).await.is_empty(), "{field} wrote nothing");
    }
    // The caller's own session and derived agent are not forgeries.
    let mut own = base.clone();
    own["session_id"] = json!(SESSION);
    own["created_by_agent"] = json!("claude");
    let reply = call(&family, "create_memory", &caller, own).await;
    assert_eq!(reply["success"], true, "{reply}");
    assert_eq!(reply["memory"]["created_by_agent"], "claude");
}

#[tokio::test]
async fn write_scope_refuses_unverified_caller() {
    let db = database(false).await;
    execute(&db, foreign_memory()).await;
    let family = started(&db).await;
    let before = memory_rows(&db).await;
    let unverified = ToolContext {
        session_id: Some(SESSION.into()),
        project_id: Some(OWNER_PROJECT.into()),
        ..ToolContext::default()
    };
    // Daemon-owned work has no memory write door yet; a later lane opens it red-first.
    let daemon_owned = ToolContext {
        caller: Some(ToolCaller::DaemonOwned {
            launcher: LauncherScope::bound(Some(USER.into())),
        }),
        ..unverified.clone()
    };
    for caller in [&unverified, &daemon_owned] {
        for (tool, arguments) in [
            (
                "create_memory",
                json!({"content":"Unverified probe.","rationale":"Scope probe."}),
            ),
            (
                "update_memory",
                json!({"memory_id":FOREIGN_MEMORY,"tags":["probe"]}),
            ),
            ("delete_memory", json!({"memory_id":FOREIGN_MEMORY})),
            ("restore_memory", json!({"memory_id":FOREIGN_MEMORY})),
            (
                "promote_memory_to_global",
                json!({"memory_id":FOREIGN_MEMORY}),
            ),
            (
                "demote_memory_from_global",
                json!({"memory_id":FOREIGN_MEMORY}),
            ),
            (
                "move_memory",
                json!({"memory_id":FOREIGN_MEMORY,"new_project_id":CALLER_PROJECT}),
            ),
        ] {
            assert_eq!(
                call(&family, tool, caller, arguments).await,
                json!({"success":false,"error":"Memory tools require a verified caller"}),
                "{tool} {:?}",
                caller.caller
            );
            assert_eq!(memory_rows(&db).await, before, "{tool} left no effect");
        }
    }
}

/// Python persists an update's normalized rationale (memory_write.py update_memory, through
/// memories_crud.py:693-697), with or without new content.
#[tokio::test]
async fn write_tools_update_persists_rationale_like_python() {
    const PROJECT: &str = "022fb328-aa03-5dcd-87e3-92ad7b370828";
    const MEMORY: &str = "9ceda0ef-5564-5ad4-9ef2-92714e8bdbba";
    let db = database(false).await;
    execute(
        &db,
        [projects(&[PROJECT]), seed!("update_memory_ok").into()].join("\n"),
    )
    .await;
    let family = started(&db).await;
    let reply = call(
        &family,
        "update_memory",
        &session_caller(PROJECT),
        json!({"memory_id":MEMORY,"rationale":"  Revised durable claim.  "}),
    )
    .await;
    assert_eq!(reply["success"], true, "{reply}");
    assert_eq!(reply["memory"]["rationale"], "Revised durable claim.");
    let row = memory_rows(&db)
        .await
        .into_iter()
        .find(|row| row["id"] == MEMORY)
        .expect("updated row");
    assert_eq!(row["rationale"], "Revised durable claim.");
}

// ---- (2) source_task_id: a canonical UUID, #N or N in the scoped project; a miss is null.
// Task paths wait on the Tasks owner's resolver and are not pinned here.
const TASK: &str = "5e55a0f1-0000-4000-8000-0000000000f1";

/// Python resolves an explicit task ref inside the project and degrades a miss to null
/// (memory_write.py derive_memory_create_provenance).
#[tokio::test]
async fn write_tools_create_resolves_task_refs_like_python() {
    let db = database(false).await;
    execute(
        &db,
        format!(
            "{}\n{}\nINSERT INTO tasks (id,project_id,title,seq_num) \
             VALUES ('{TASK}','{CREATE_PROJECT}','Task reference case',7);",
            projects(&[CREATE_PROJECT]),
            calling_session("claude")
        ),
    )
    .await;
    let family = started(&db).await;
    // Python reads bare N as #N (storage/tasks/_id.py:59-80). It has no <project>#N task form;
    // natively an unknown form names no task and records none. Python sends '<uuid>#7' down its
    // five-part UUID branch (:92-100) and fails the create with an uncaught database error, a
    // recorded divergence (coordinator 05bc9848).
    let qualified = format!("{CREATE_PROJECT}#7");
    for (case, (reference, expected)) in [
        ("#7", json!(TASK)),
        (TASK, json!(TASK)),
        ("#8", Value::Null),
        ("7", json!(TASK)),
        (qualified.as_str(), Value::Null),
    ]
    .into_iter()
    .enumerate()
    {
        let reply = call(
            &family,
            "create_memory",
            &session_caller(CREATE_PROJECT),
            json!({
                "content": format!("Task reference case {case}."),
                "rationale": "Task reference probe.",
                "source_task_id": reference,
            }),
        )
        .await;
        assert_eq!(reply["success"], true, "{reference}: {reply}");
        assert_eq!(reply["memory"]["source_task_id"], expected, "{reference}");
    }
}

// ---- (3) session_id: a canonical UUID, #N, N or <project>#N. A confined caller's must name
// its own session; an unconfined caller's miss is null. Session id and external-id prefixes
// wait on the Sessions owner's resolver and are not pinned here.

/// Python resolves `#N` session refs inside the current project (session_resolution.py).
#[tokio::test]
async fn write_tools_create_resolves_session_refs_like_python() {
    let db = database(false).await;
    execute(
        &db,
        format!(
            "{}\n{}\nUPDATE sessions SET seq_num = 5 WHERE id = '{SESSION}';",
            projects(&[CREATE_PROJECT]),
            calling_session("claude")
        ),
    )
    .await;
    let family = started(&db).await;
    let session = session_caller(CREATE_PROJECT);
    let operator = api_key_caller(CREATE_PROJECT);
    // Bare N reads as #N, and <project>#N names a live project by UUID, then by name
    // (session_resolution.py:16-35, :87-100).
    let by_uuid = format!("{CREATE_PROJECT}#5");
    let by_name = format!("memory write case {CREATE_PROJECT}#5");
    let unknown_project = format!("{ABSENT_PROJECT}#5");
    for (case, (caller, reference, expected)) in [
        (&session, "#5", json!(SESSION)),
        (&operator, "#5", json!(SESSION)),
        (&operator, "#9", Value::Null),
        (&session, "5", json!(SESSION)),
        (&operator, "5", json!(SESSION)),
        (&operator, by_uuid.as_str(), json!(SESSION)),
        (&session, by_name.as_str(), json!(SESSION)),
        (&operator, unknown_project.as_str(), Value::Null),
    ]
    .into_iter()
    .enumerate()
    {
        let reply = call(
            &family,
            "create_memory",
            caller,
            json!({
                "content": format!("Session reference case {case}."),
                "rationale": "Session reference probe.",
                "session_id": reference,
            }),
        )
        .await;
        assert_eq!(reply["success"], true, "{case} {reference}: {reply}");
        let rows = memory_rows(&db).await;
        let row = rows
            .iter()
            .find(|row| row["content"] == format!("Session reference case {case}."))
            .expect("created row");
        assert_eq!(row["source_session_id"], expected, "{case} {reference}");
    }
    // A confined caller's ref that resolves to no session, or to another, is a forgery.
    let before = memory_rows(&db).await;
    assert_eq!(
        call(
            &family,
            "create_memory",
            &session,
            json!({"content":"Session forgery case.","rationale":"Scope probe.","session_id":"#9"}),
        )
        .await,
        json!({"success":false,"error":"session_id does not name the calling session"}),
    );
    assert_eq!(memory_rows(&db).await, before, "the forgery wrote nothing");
}

const GOBBY_PROJECT: &str = "5e55a0f1-0000-4000-8000-0000000000d3";
const RETIRED_GOBBY_PROJECT: &str = "5e55a0f1-0000-4000-8000-0000000000d4";
const PERSONAL_PROJECT: &str = "00000000-0000-0000-0000-000000060887";

/// (a) Python's update_memory resolves within the current project's visible rows, its own
/// and the globals, and updates through update_memory_scoped(project_visible)
/// (memory_write.py:384-393; memories_crud.py:616-638), so an operator key in one project
/// edits another project's global row.
#[tokio::test]
async fn write_tools_update_reaches_visible_globals_like_python() {
    let db = database(false).await;
    execute(&db, foreign_memory()).await;
    let family = started(&db).await;
    let reply = call(
        &family,
        "update_memory",
        &api_key_caller(CALLER_PROJECT),
        json!({"memory_id":FOREIGN_MEMORY,"tags":["probe"]}),
    )
    .await;
    assert_eq!(reply["success"], true, "{reply}");
    assert_eq!(reply["memory"]["project_id"], OWNER_PROJECT, "{reply}");
    assert_eq!(reply["memory"]["is_global"], true, "{reply}");
    let rows = memory_rows(&db).await;
    let row = rows
        .iter()
        .find(|row| row["id"] == FOREIGN_MEMORY)
        .expect("updated row");
    assert_eq!(row["tags"], json!(["probe"]));
    assert_eq!(row["project_id"], OWNER_PROJECT, "the owner is unchanged");
}

/// (b) Python's delete_memory_scoped deletes an owned row, or a global row when the caller's
/// project is the live project named gobby (memories_crud.py:800-828).
#[tokio::test]
async fn write_tools_delete_lets_the_gobby_project_remove_globals_like_python() {
    let db = database(false).await;
    execute(
        &db,
        format!(
            "{} INSERT INTO projects (id,name) VALUES ('{GOBBY_PROJECT}','gobby'); \
             INSERT INTO projects (id,name,deleted_at) \
                 VALUES ('{RETIRED_GOBBY_PROJECT}','gobby','2026-01-02 00:00:00+00');",
            foreign_memory()
        ),
    )
    .await;
    let family = started(&db).await;
    let before = memory_rows(&db).await;
    for project in [CALLER_PROJECT, RETIRED_GOBBY_PROJECT] {
        assert_eq!(
            call(
                &family,
                "delete_memory",
                &api_key_caller(project),
                json!({"memory_id":FOREIGN_MEMORY}),
            )
            .await,
            json!({"success":false,"error":format!("Memory {FOREIGN_MEMORY} not found")}),
            "{project}"
        );
        assert_eq!(memory_rows(&db).await, before, "{project} left no effect");
    }
    assert_eq!(
        call(
            &family,
            "delete_memory",
            &api_key_caller(GOBBY_PROJECT),
            json!({"memory_id":FOREIGN_MEMORY}),
        )
        .await,
        json!({"success":true})
    );
    let rows = memory_rows(&db).await;
    assert!(
        rows.iter().all(|row| row["id"] != FOREIGN_MEMORY),
        "the gobby project deleted the global row"
    );
}

/// (e) Python's get_current_project_id gives no project for an unusable context id, and the
/// tools fall back to the personal project (memory_scope.py:20-33); a malformed id is never a
/// refusal.
#[tokio::test]
async fn write_tools_read_a_malformed_project_as_none_like_python() {
    let db = database(false).await;
    let family = started(&db).await;
    let reply = call(
        &family,
        "create_memory",
        &api_key_caller("not-a-project-id"),
        json!({"content":"Malformed project case.","rationale":"Scope probe."}),
    )
    .await;
    assert_eq!(reply["success"], true, "{reply}");
    assert_eq!(reply["memory"]["project_id"], PERSONAL_PROJECT, "{reply}");
}

/// Python's validate_memory_type refuses an unknown type with its repr and the accepted list
/// (memories_models.py:31), on create and on update, and update checks it before it resolves
/// the memory (memory_write.py:379-384).
#[tokio::test]
async fn write_tools_refuse_unknown_memory_types_like_python() {
    let db = database(false).await;
    execute(&db, projects(&[CREATE_PROJECT])).await;
    let family = started(&db).await;
    let before = memory_rows(&db).await;
    let refusal = json!({
        "success": false,
        "error": "Invalid memory_type 'note'; expected one of: fact, preference, pattern, context",
    });
    let caller = api_key_caller(CREATE_PROJECT);
    assert_eq!(
        call(
            &family,
            "create_memory",
            &caller,
            json!({"content":"Unknown type case.","rationale":"Type probe.","memory_type":"note"}),
        )
        .await,
        refusal
    );
    assert_eq!(
        call(
            &family,
            "update_memory",
            &caller,
            json!({"memory_id":FOREIGN_MEMORY,"memory_type":"note"}),
        )
        .await,
        refusal
    );
    assert_eq!(memory_rows(&db).await, before, "nothing was written");
}

/// (b) for a confined caller: delete_memory_scoped holds every caller to the same rule, so a
/// session bearer of the live gobby project deletes a global row (memories_crud.py:800-828).
#[tokio::test]
async fn write_tools_delete_lets_a_confined_gobby_caller_remove_globals_like_python() {
    let db = database(false).await;
    execute(
        &db,
        format!(
            "{} INSERT INTO projects (id,name) VALUES ('{GOBBY_PROJECT}','gobby');",
            foreign_memory()
        ),
    )
    .await;
    let family = started(&db).await;
    assert_eq!(
        call(
            &family,
            "delete_memory",
            &session_caller(GOBBY_PROJECT),
            json!({"memory_id":FOREIGN_MEMORY}),
        )
        .await,
        json!({"success":true})
    );
    assert!(
        memory_rows(&db)
            .await
            .iter()
            .all(|row| row["id"] != FOREIGN_MEMORY),
        "the confined gobby caller deleted the global row"
    );
}

#[tokio::test]
async fn restricted_memory_writes_keep_the_own_project_operations() {
    let db = database(false).await;
    execute(
        &db,
        format!(
            "{} {} INSERT INTO memories
             (id,project_id,is_global,memory_type,content,source_type,tags,
              rationale,created_at,updated_at,deleted_at,dream_action)
             VALUES ('{MOVE_MEMORY}','{CREATE_PROJECT}',false,'fact','A dormant record.',
                     'user','[]'::jsonb,'Fixture restore.','2026-01-01 00:00:00+00',
                     '2026-01-01 00:00:00+00','2026-01-01 00:00:00+00','delete');",
            projects(&[CREATE_PROJECT]),
            calling_session("claude")
        ),
    )
    .await;
    let family = started(&db).await;
    let caller = session_caller(CREATE_PROJECT);
    let policy = MemoryWritePolicy::Restrict;
    let created = family
        .write_tool_with_policy(
            "create_memory",
            &caller,
            json!({
                "content":"The orchard soil sample needs a second reading in the spring.",
                "rationale":"Keep the scheduled sampling decision for future field work."
            }),
            policy,
        )
        .await
        .unwrap();
    assert_eq!(created["success"], true, "{created}");
    assert_eq!(created["memory"]["project_id"], CREATE_PROJECT);
    assert_eq!(created["memory"]["created_by_agent"], "claude");
    let id = created["memory"]["id"].as_str().unwrap();
    let created_rows = memory_rows(&db).await;
    let created_row = created_rows.iter().find(|row| row["id"] == id).unwrap();
    assert_eq!(created_row["source_session_id"], SESSION);
    for (tool, arguments) in [
        ("update_memory", json!({"memory_id":id,"tags":["orchard"]})),
        ("promote_memory_to_global", json!({"memory_id":id})),
        ("demote_memory_from_global", json!({"memory_id":id})),
        (
            "move_memory",
            json!({"memory_id":id,"new_project_id":CREATE_PROJECT}),
        ),
        ("restore_memory", json!({"memory_id":MOVE_MEMORY})),
        ("delete_memory", json!({"memory_id":id})),
    ] {
        let reply = family
            .write_tool_with_policy(tool, &caller, arguments, policy)
            .await
            .unwrap();
        assert_eq!(reply["success"], true, "{tool}: {reply}");
    }
    let rows = memory_rows(&db).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], MOVE_MEMORY);
    assert!(rows[0]["deleted_at"].is_null());
}

#[tokio::test]
async fn visible_global_writes_apply_to_eligible_operations_without_changing_owner() {
    let db = database(false).await;
    execute(
        &db,
        format!(
            "{} INSERT INTO memories (id, project_id, content, is_global)
             VALUES ('{MOVE_MEMORY}', '{OWNER_PROJECT}', 'Second visible fixture', TRUE);",
            foreign_memory()
        ),
    )
    .await;
    let family = started(&db).await;
    let caller = session_caller(CALLER_PROJECT);
    let policy = MemoryWritePolicy::VisibleGlobal;
    for (tool, args, is_global) in [
        (
            "update_memory",
            json!({"memory_id":FOREIGN_MEMORY,"tags":["orchard"]}),
            true,
        ),
        (
            "promote_memory_to_global",
            json!({"memory_id":FOREIGN_MEMORY}),
            true,
        ),
        (
            "demote_memory_from_global",
            json!({"memory_id":FOREIGN_MEMORY}),
            false,
        ),
    ] {
        let reply = family
            .write_tool_with_policy(tool, &caller, args, policy)
            .await
            .unwrap();
        assert_eq!(reply["success"], true, "{tool}: {reply}");
        assert_eq!(reply["memory"]["project_id"], OWNER_PROJECT, "{tool}");
        assert_eq!(reply["memory"]["is_global"], is_global, "{tool}");
    }
    let deleted = family
        .write_tool_with_policy(
            "delete_memory",
            &caller,
            json!({"memory_id":MOVE_MEMORY}),
            policy,
        )
        .await
        .unwrap();
    assert_eq!(deleted, json!({"success":true}));
    let rows = memory_rows(&db).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], FOREIGN_MEMORY);
    assert_eq!(rows[0]["project_id"], OWNER_PROJECT);
    assert_eq!(rows[0]["tags"], json!(["orchard"]));
    assert_eq!(rows[0]["is_global"], false);
}

#[tokio::test]
async fn visible_global_writes_refuse_private_rows_and_inapplicable_operations_without_effects() {
    let db = database(false).await;
    execute(
        &db,
        format!(
            "{} UPDATE memories SET is_global = FALSE WHERE id = '{FOREIGN_MEMORY}';",
            foreign_memory()
        ),
    )
    .await;
    let family = started(&db).await;
    let caller = session_caller(CALLER_PROJECT);
    let policy = MemoryWritePolicy::VisibleGlobal;
    let rows = memory_rows(&db).await;
    let changes = projection_change_count(&db).await;
    for id in [FOREIGN_MEMORY, MOVE_MEMORY] {
        for (tool, args) in [
            ("update_memory", json!({"memory_id":id,"tags":["orchard"]})),
            ("delete_memory", json!({"memory_id":id})),
            ("promote_memory_to_global", json!({"memory_id":id})),
            ("demote_memory_from_global", json!({"memory_id":id})),
        ] {
            let reply = family
                .write_tool_with_policy(tool, &caller, args, policy)
                .await
                .unwrap();
            assert_eq!(
                reply,
                json!({"success":false,"error":format!("Memory {id} not found")}),
                "{tool}"
            );
        }
    }
    for (tool, args) in [
        (
            "create_memory",
            json!({"content":"Fixture memory", "rationale":"Fixture rationale"}),
        ),
        ("restore_memory", json!({"memory_id":FOREIGN_MEMORY})),
        (
            "move_memory",
            json!({"memory_id":FOREIGN_MEMORY,"new_project_id":CALLER_PROJECT}),
        ),
    ] {
        let reply = family
            .write_tool_with_policy(tool, &caller, args, policy)
            .await
            .unwrap();
        assert_eq!(
            reply,
            json!({"success":false,"error":"Memory write policy does not apply to this operation"}),
            "{tool}"
        );
    }
    assert_eq!(memory_rows(&db).await, rows);
    assert_eq!(projection_change_count(&db).await, changes);
}

#[tokio::test]
async fn restricted_memory_writes_refuse_foreign_rows_without_side_effects() {
    let db = database(false).await;
    execute(
        &db,
        format!(
            "{} INSERT INTO projects (id,name) VALUES ('{GOBBY_PROJECT}','gobby');",
            foreign_memory()
        ),
    )
    .await;
    let family = started(&db).await;
    let caller = session_caller(GOBBY_PROJECT);
    let rows = memory_rows(&db).await;
    let changes = projection_change_count(&db).await;
    let policy = MemoryWritePolicy::Restrict;
    for id in [FOREIGN_MEMORY, MOVE_MEMORY] {
        for (tool, arguments) in [
            ("update_memory", json!({"memory_id":id,"tags":["orchard"]})),
            ("promote_memory_to_global", json!({"memory_id":id})),
            ("demote_memory_from_global", json!({"memory_id":id})),
            (
                "move_memory",
                json!({"memory_id":id,"new_project_id":GOBBY_PROJECT}),
            ),
            ("restore_memory", json!({"memory_id":id})),
            ("delete_memory", json!({"memory_id":id})),
        ] {
            let reply = family
                .write_tool_with_policy(tool, &caller, arguments, policy)
                .await
                .unwrap();
            assert_eq!(
                reply,
                json!({"success":false,"error":format!("Memory {id} not found")}),
                "{tool}"
            );
        }
    }
    let rejected_create = family
        .write_tool_with_policy(
            "create_memory",
            &caller,
            json!({
                "content":"The orchard soil sample needs a second reading in the spring.",
                "rationale":"Keep the scheduled sampling decision for future field work.",
                "session_id":OTHER_SESSION
            }),
            policy,
        )
        .await
        .unwrap();
    assert_eq!(
        rejected_create,
        json!({"success":false,"error":"session_id does not name the calling session"})
    );
    assert_eq!(memory_rows(&db).await, rows);
    assert_eq!(projection_change_count(&db).await, changes);
}

/// An update that resolves a row but cannot reach it reports the resolved id, as
/// update_memory_scoped raises with it (memories_crud.py:663); delete keeps the reference it
/// was given (memory_write.py:433-441). The resolved id is always one the caller's read scope
/// already shows: resolution sees only the current project's rows and the globals
/// (memory_scope.py:36-43).
#[tokio::test]
async fn write_tools_update_reports_the_resolved_id_when_unreachable() {
    let db = database(false).await;
    execute(&db, foreign_memory()).await;
    let family = started(&db).await;
    let before = memory_rows(&db).await;
    let prefix = &FOREIGN_MEMORY[..30];
    let caller = session_caller(CALLER_PROJECT);
    assert_eq!(
        call(
            &family,
            "update_memory",
            &caller,
            json!({"memory_id":prefix,"tags":["probe"]}),
        )
        .await,
        json!({"success":false,"error":format!("Memory {FOREIGN_MEMORY} not found")})
    );
    assert_eq!(
        call(
            &family,
            "delete_memory",
            &caller,
            json!({"memory_id":prefix})
        )
        .await,
        json!({"success":false,"error":format!("Memory {prefix} not found")})
    );
    assert_eq!(memory_rows(&db).await, before, "nothing changed");
}
