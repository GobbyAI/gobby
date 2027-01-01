//! Rule-driven memory surfacing through the isolated Memory fixture.
//!
//! Python's tool is src/gobby/mcp_proxy/tools/memory_surface.py:107-176. Every exit that is
//! not a search answers the bare empty index, which has no `reshow_after_injections` key; a
//! search, even one with no hits, carries it.

use std::sync::Arc;

use axum::{Json, Router, extract::Path, routing::post};
use gobby_core::{family::ConfigEpoch, route_family::RouteFamily};
use gobby_memory::MemoryFamily;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use super::{
    context, context_with_config, database, execute, pool,
    search::{SERVING_COLLECTION, serving_epoch},
};

const SURFACE: &str = "surface_memories";
const CONTRACT: &str =
    include_str!("../../../tests/contracts/v3/memory_engines_surface_index_lines.json");
const FAULT_SEED: &str =
    include_str!("../../../tests/contracts/v3/seeds/memory_mcp_search_memories_internal_error.sql");

const USER: &str = "00000000-0000-4000-8000-00000000e5a1";
const MACHINE: &str = "00000000-0000-4000-8000-00000000e5b1";
/// The project the surfaced session belongs to.
const PROJECT: &str = "00000000-0000-4000-8000-00000000e5c1";
/// The project the caller's token names, which is not the session row's project.
const TOKEN_PROJECT: &str = "00000000-0000-4000-8000-00000000e5c2";
/// The recorded contract's project, so the recorded memory ids are the stored ones.
const CONTRACT_PROJECT: &str = "2037ea96-dcf9-53de-b3c6-454747111cae";
/// The search_memories internal-error seed's project, whose one memory cannot be read.
const FAULT_PROJECT: &str = "6f464fab-b60f-596a-8dd8-a3a725ee7705";

const SESSION: &str = "00000000-0000-4000-8000-00000000e5d1";
const QUIET_SESSION: &str = "00000000-0000-4000-8000-00000000e5d2";
const OTHER_SESSION: &str = "00000000-0000-4000-8000-00000000e5d3";
const CONTRACT_SESSION: &str = "00000000-0000-4000-8000-00000000e5d4";
const FAULT_SESSION: &str = "00000000-0000-4000-8000-00000000e5d5";
const TOKEN_SESSION: &str = "00000000-0000-4000-8000-00000000e5d6";
const UNKNOWN_SESSION: &str = "00000000-0000-4000-8000-00000000e5d9";

const LIGHTHOUSE: &str = "00000000-0000-4000-8000-00000000e501";
const DECOY: &str = "00000000-0000-4000-8000-00000000e502";
const LESSON: &str = "00000000-0000-4000-8000-00000000e503";
const ELSEWHERE: &str = "00000000-0000-4000-8000-00000000e504";
const SIX_WORDS: &str = "Where is the lighthouse lamp kept";
const FIVE_WORDS: &str = "Where is the lighthouse kept";
/// Seven words, over the six-word floor, and a lifecycle instruction under twelve words:
/// not substantive, so the turn searches the session's last assistant message instead
/// (prompt_triage.py:75-93).
const LIFECYCLE: &str = "please close the task for this session";

/// A session bearer whose verified claims name `project` and `session`.
fn caller(project: &str, session: &str) -> gobby_core::mcp::ToolContext {
    gobby_core::mcp::ToolContext {
        session_id: Some(session.into()),
        project_id: Some(project.into()),
        caller: Some(gobby_core::mcp::ToolCaller::Session {
            session_id: session.into(),
            user_id: Some(USER.into()),
            project_id: project.into(),
        }),
        ..gobby_core::mcp::ToolContext::default()
    }
}

/// The 500-code-point tail Python keeps (assistant_text.py:6-8) starts at `lighthouse`; the
/// decoy sits before it. Every filler code point is two UTF-8 bytes, so a byte-counted tail
/// would drop `lighthouse` too.
fn last_assistant_message() -> String {
    let tail = format!("lighthouse {}é", "é ".repeat(244));
    assert_eq!(tail.chars().count(), 500);
    format!("decoyword {tail}")
}

fn empty(trigger: &str) -> Value {
    json!({"success": true, "trigger": trigger, "count": 0, "memories": []})
}

fn ids(reply: Option<&Value>) -> Vec<&str> {
    reply
        .and_then(|reply| reply["memories"].as_array())
        .map_or_else(Vec::new, |rows| {
            rows.iter().filter_map(|row| row["id"].as_str()).collect()
        })
}

/// The session rows and memories every keyword case reads.
async fn seed(db: &gobby_test_support::database::RunDatabase) {
    let tail = last_assistant_message();
    let readings: String = (0..7)
        .map(|index| {
            format!(
                ",('00000000-0000-4000-8000-0000000e5f0{index}', '{PROJECT}', 'fact',
                   'Calibration reading number {index}', '[]'::jsonb, NULL)"
            )
        })
        .collect();
    execute(
        db,
        format!(
            "INSERT INTO projects (id, name) VALUES
                ('{PROJECT}', 'surface'), ('{TOKEN_PROJECT}', 'token'),
                ('{FAULT_PROJECT}', 'surface fault');
             INSERT INTO users (id, email, name, password_hash)
                VALUES ('{USER}', 'surface@example.test', 'surface', 'surface');
             INSERT INTO machines (id, hostname, owner_user_id)
                VALUES ('{MACHINE}', 'surface-host', '{USER}');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id,
                                   last_assistant_content) VALUES
                ('{SESSION}', 'surface-session', '{MACHINE}', 'claude', '{PROJECT}', '{tail}'),
                ('{QUIET_SESSION}', 'surface-quiet', '{MACHINE}', 'claude', '{PROJECT}', NULL),
                ('{OTHER_SESSION}', 'surface-other', '{MACHINE}', 'claude', '{PROJECT}', NULL),
                ('{TOKEN_SESSION}', 'surface-token', '{MACHINE}', 'claude', '{TOKEN_PROJECT}', NULL),
                ('{FAULT_SESSION}', 'surface-fault', '{MACHINE}', 'claude', '{FAULT_PROJECT}',
                 NULL);
             INSERT INTO memories (id, project_id, memory_type, content, tags, rationale) VALUES
                ('{LIGHTHOUSE}', '{PROJECT}', 'fact', 'The lighthouse lamp is kept in the tower.',
                 '[]'::jsonb, 'when: tending the lighthouse'),
                ('{DECOY}', '{PROJECT}', 'fact', 'A decoyword note.', '[]'::jsonb, NULL),
                ('{LESSON}', '{PROJECT}', 'pattern', 'Lighthouse lesson from a review.',
                 '[\"review-lesson\"]'::jsonb, NULL),
                ('{ELSEWHERE}', '{TOKEN_PROJECT}', 'fact', 'The other lighthouse.',
                 '[]'::jsonb, NULL)
                {readings};
             {FAULT_SEED}"
        ),
    )
    .await;
}

async fn started(
    db: &gobby_test_support::database::RunDatabase,
    epoch: Option<ConfigEpoch>,
) -> MemoryFamily {
    let family = MemoryFamily::record_fixture();
    let context = match epoch {
        Some(epoch) => context_with_config(pool(db.url()), epoch),
        None => context(pool(db.url())),
    };
    RouteFamily::<()>::start(&family, &context)
        .await
        .expect("bind isolated surfacing fixture");
    family
}

async fn surface(
    family: &MemoryFamily,
    context: &gobby_core::mcp::ToolContext,
    text: &str,
    trigger: &str,
    session: &str,
) -> Option<Value> {
    family
        .write_tool_fixture(
            SURFACE,
            context,
            json!({"text": text, "trigger": trigger, "session_id": session}),
        )
        .await
}

#[tokio::test]
async fn surface_memories_matches_recorded_contract() {
    let recording: Value = serde_json::from_str(CONTRACT).expect("recorded surfacing contract");
    let recorded = &recording["response"]["result"];
    let first = recorded["memories"][0]["id"]
        .as_str()
        .expect("first id")
        .to_owned();
    let second = recorded["memories"][1]["id"]
        .as_str()
        .expect("second id")
        .to_owned();
    let db = database(true).await;
    execute(
        &db,
        format!(
            "INSERT INTO projects (id, name) VALUES ('{CONTRACT_PROJECT}', 'surface contract');
             INSERT INTO users (id, email, name, password_hash)
                VALUES ('{USER}', 'surface@example.test', 'surface', 'surface');
             INSERT INTO machines (id, hostname, owner_user_id)
                VALUES ('{MACHINE}', 'surface-host', '{USER}');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id)
                VALUES ('{CONTRACT_SESSION}', 'surface-contract', '{MACHINE}', 'claude',
                        '{CONTRACT_PROJECT}');
             INSERT INTO memories (id, project_id, memory_type, content, rationale) VALUES
                ('{first}', '{CONTRACT_PROJECT}', 'fact',
                 'The corpus surfaces a pinned memory with its reason.',
                 'Its reason becomes the when clause.'),
                ('{second}', '{CONTRACT_PROJECT}', 'fact',
                 'The corpus surfaces a pinned memory without a reason.', NULL);"
        ),
    )
    .await;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind stub");
    let address = listener.local_addr().expect("stub address");
    let hits = json!({"result": [
        {"id": first, "score": 0.9}, {"id": second, "score": 0.8}
    ], "status": "ok"});
    let app = Router::new()
        .route(
            "/v1/embeddings",
            post(|Json(_): Json<Value>| async move {
                Json(json!({"data": [{"index": 0, "embedding": [1.0, 0.0, 0.0]}]}))
            }),
        )
        .route(
            "/collections/{collection}/points/search",
            post(
                move |Path(collection): Path<String>, Json(_): Json<Value>| {
                    let hits = hits.clone();
                    async move {
                        assert_eq!(collection, SERVING_COLLECTION);
                        Json(hits)
                    }
                },
            ),
        )
        .route(
            "/collections/{collection}/points",
            post(|Json(_): Json<Value>| async move { Json(json!({"result": [], "status": "ok"})) }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.expect("stub") });
    let epoch = serving_epoch(
        &db,
        &format!("http://{address}/v1"),
        json!({
            "databases.qdrant.url": format!("http://{address}"),
            "databases.falkordb.graph_search": false
        }),
    )
    .await;
    let family = started(&db, Some(epoch)).await;

    let arguments = &recording["invocation"]["arguments"];
    let mut actual = surface(
        &family,
        &caller(CONTRACT_PROJECT, CONTRACT_SESSION),
        arguments["text"].as_str().expect("recorded text"),
        arguments["trigger"].as_str().expect("recorded trigger"),
        CONTRACT_SESSION,
    )
    .await;
    // The recording normalizes each `updated_at` to a timestamp placeholder, and the oracle
    // normalizes ranking ties: both hits match the query equally, so compare them by id.
    if let Some(rows) = actual
        .as_mut()
        .and_then(|reply| reply["memories"].as_array_mut())
    {
        for row in rows.iter_mut() {
            if row["updated_at"].is_string() {
                row["updated_at"] = json!("@ts@");
            }
        }
        rows.sort_by_key(|row| row["id"].as_str().map(str::to_owned));
    }
    let mut expected = json!({"success": true});
    expected
        .as_object_mut()
        .expect("reply object")
        .extend(recorded.as_object().expect("recorded result").clone());
    if let Some(rows) = expected["memories"].as_array_mut() {
        rows.sort_by_key(|row| row["id"].as_str().map(str::to_owned));
    }
    server.abort();
    let _ = server.await;
    assert_eq!(actual, Some(expected));
}

#[tokio::test]
async fn surface_memories_turn_floor_and_session_project() {
    let db = database(true).await;
    seed(&db).await;
    let family = started(&db, None).await;
    let token = caller(TOKEN_PROJECT, SESSION);

    // Five words is under the floor: the bare empty index, with no search.
    assert_eq!(
        surface(&family, &token, FIVE_WORDS, "turn", SESSION).await,
        Some(empty("turn"))
    );
    // Six words is searched in the session row's project, never the token's; review
    // lessons are excluded.
    let searched = surface(&family, &token, SIX_WORDS, "turn", SESSION).await;
    assert_eq!(ids(searched.as_ref()), vec![LIGHTHOUSE]);
    assert_eq!(
        searched.as_ref().map(|reply| &reply["count"]),
        Some(&json!(1))
    );
    assert_eq!(
        searched
            .as_ref()
            .map(|reply| &reply["reshow_after_injections"]),
        Some(&json!(5))
    );
    // The floor applies to the turn trigger only.
    let task = surface(&family, &token, FIVE_WORDS, "task", SESSION).await;
    assert_eq!(ids(task.as_ref()), vec![LIGHTHOUSE]);
    assert_eq!(
        task.as_ref().map(|reply| &reply["trigger"]),
        Some(&json!("task"))
    );
    // A search with no hits still carries the re-show horizon.
    assert_eq!(
        surface(
            &family,
            &token,
            "Nothing stored matches this zzqv query",
            "spawn_agent",
            SESSION
        )
        .await,
        Some(json!({
            "success": true, "trigger": "spawn_agent", "count": 0, "memories": [],
            "reshow_after_injections": 5
        }))
    );
    // Five hits at most.
    let many = surface(
        &family,
        &token,
        "Calibration reading number",
        "handoff",
        SESSION,
    )
    .await;
    assert_eq!(ids(many.as_ref()).len(), 5);
}

#[tokio::test]
async fn surface_memories_resolves_a_managed_agents_explicit_session() {
    let db = database(true).await;
    seed(&db).await;
    let family = started(&db, None).await;
    let mut context = gobby_core::mcp::ToolContext {
        session_id: Some(SESSION.into()),
        project_id: Some(PROJECT.into()),
        ..gobby_core::mcp::ToolContext::default()
    };
    assert_eq!(
        surface(&family, &context, SIX_WORDS, "turn", SESSION).await,
        Some(empty("turn")),
        "unverified dispatch hints do not authorize surfacing"
    );
    context.caller = Some(gobby_core::mcp::ToolCaller::Agent {
        session_id: SESSION.into(),
        user_id: Some(USER.into()),
        project_id: PROJECT.into(),
        agent_run_id: Some("00000000-0000-4000-8000-00000000e5e1".into()),
    });
    let own = surface(&family, &context, SIX_WORDS, "turn", SESSION).await;
    assert_eq!(ids(own.as_ref()), vec![LIGHTHOUSE]);
    assert_eq!(
        own.as_ref().map(|reply| &reply["reshow_after_injections"]),
        Some(&json!(5))
    );
    let other = surface(&family, &context, SIX_WORDS, "turn", OTHER_SESSION).await;
    assert_eq!(ids(other.as_ref()), vec![LIGHTHOUSE]);
}

#[tokio::test]
async fn surface_memories_keeps_a_verified_agent_in_its_project() {
    let db = database(true).await;
    seed(&db).await;
    let family = started(&db, None).await;
    let context = gobby_core::mcp::ToolContext {
        session_id: Some(SESSION.into()),
        project_id: Some(PROJECT.into()),
        caller: Some(gobby_core::mcp::ToolCaller::Agent {
            session_id: SESSION.into(),
            user_id: Some(USER.into()),
            project_id: PROJECT.into(),
            agent_run_id: Some("00000000-0000-4000-8000-00000000e5e1".into()),
        }),
        ..gobby_core::mcp::ToolContext::default()
    };
    let query = "The other lighthouse.";
    let token = caller(TOKEN_PROJECT, TOKEN_SESSION);
    let control = surface(&family, &token, query, "task", TOKEN_SESSION).await;
    assert_eq!(ids(control.as_ref()), vec![ELSEWHERE]);
    assert_eq!(
        surface(&family, &context, query, "task", TOKEN_SESSION).await,
        Some(empty("task"))
    );
}

#[tokio::test]
async fn surface_memories_falls_back_to_the_last_assistant_tail() {
    let db = database(true).await;
    seed(&db).await;
    let family = started(&db, None).await;
    let token = caller(PROJECT, SESSION);

    // A non-substantive prompt of six words searches the 500-code-point tail: the
    // lighthouse, never the decoy before the tail.
    let lifecycle = surface(&family, &token, LIFECYCLE, "turn", SESSION).await;
    assert_eq!(ids(lifecycle.as_ref()), vec![LIGHTHOUSE]);
    // A missing prompt takes the same fallback.
    let missing = surface(&family, &token, "", "turn", SESSION).await;
    assert_eq!(ids(missing.as_ref()), vec![LIGHTHOUSE]);
    // With no assistant text there is nothing to search.
    let quiet = caller(PROJECT, QUIET_SESSION);
    assert_eq!(
        surface(&family, &quiet, LIFECYCLE, "turn", QUIET_SESSION).await,
        Some(empty("turn"))
    );
    // Other triggers never fall back: blank text is the empty index.
    assert_eq!(
        surface(&family, &token, "   ", "task", SESSION).await,
        Some(empty("task"))
    );
}

#[tokio::test]
async fn surface_memories_reads_the_reshow_horizon_from_config() {
    let db = database(true).await;
    seed(&db).await;
    let epoch = ConfigEpoch {
        revision: 0,
        active_values: Arc::new(
            json!({"memory.index_reshow_after_injections": 9})
                .as_object()
                .expect("config object")
                .clone(),
        ),
    };
    let family = started(&db, Some(epoch)).await;
    let reply = surface(
        &family,
        &caller(PROJECT, SESSION),
        SIX_WORDS,
        "turn",
        SESSION,
    )
    .await;
    assert_eq!(
        reply
            .as_ref()
            .map(|reply| &reply["reshow_after_injections"]),
        Some(&json!(9))
    );
}

#[tokio::test]
async fn surface_memories_never_fails_its_caller() {
    let db = database(true).await;
    seed(&db).await;
    let family = started(&db, None).await;

    // An unreadable memory faults the search: the empty index, never an error.
    assert_eq!(
        surface(
            &family,
            &caller(FAULT_PROJECT, FAULT_SESSION),
            "Corpus memory for the internal error case",
            "turn",
            FAULT_SESSION
        )
        .await,
        Some(empty("turn"))
    );
    // The caller's own session resolves to nothing: no session row, so no project to search.
    assert_eq!(
        surface(
            &family,
            &caller(PROJECT, UNKNOWN_SESSION),
            SIX_WORDS,
            "task",
            UNKNOWN_SESSION
        )
        .await,
        Some(empty("task"))
    );
    // An explicit inner session target scopes API-key search to that session's project.
    let api_key = gobby_core::mcp::ToolContext {
        session_id: Some(SESSION.into()),
        project_id: Some(PROJECT.into()),
        caller: Some(gobby_core::mcp::ToolCaller::ApiKey {
            user_id: USER.into(),
        }),
        ..gobby_core::mcp::ToolContext::default()
    };
    let index = surface(&family, &api_key, SIX_WORDS, "task", SESSION)
        .await
        .expect("an index for the named session");
    assert_eq!(index["success"], true);
    assert_eq!(index["trigger"], "task");
    assert_eq!(index["count"], 1);
    assert_eq!(index["reshow_after_injections"], 5);
    let memories = index["memories"].as_array().expect("a memory list");
    assert_eq!(memories.len(), 1);
    assert_eq!(memories[0]["id"], LIGHTHOUSE);

    let other = surface(
        &family,
        &caller(PROJECT, SESSION),
        SIX_WORDS,
        "handoff",
        OTHER_SESSION,
    )
    .await;
    assert_eq!(ids(other.as_ref()), vec![LIGHTHOUSE]);

    let run = "00000000-0000-4000-8000-00000000e5e2";
    let pool = pool(db.url());
    let step_id: i64 = pool
        .get()
        .await
        .expect("isolated fixture connection")
        .query_one(
            "WITH execution AS (
                INSERT INTO pipeline_executions (id, project_id, pipeline_name, status)
                VALUES ($1::text::uuid, $2::text::uuid, 'surface-fixture', 'running')
                RETURNING id
             )
             INSERT INTO step_executions (execution_id, step_id, status)
             SELECT id, 'surface', 'running' FROM execution RETURNING id::int8",
            &[&run, &PROJECT],
        )
        .await
        .expect("isolated pipeline step")
        .get(0);
    let fact = gobby_core::admission::verify_run_fact(&pool, run, step_id, PROJECT)
        .await
        .expect("read the fixture run fact")
        .expect("the fixture step is running");
    let pipeline = gobby_core::mcp::ToolContext {
        caller: Some(gobby_core::mcp::ToolCaller::DaemonOwned {
            launcher: gobby_core::mcp::LauncherScope::unbound().with_run_fact(fact),
        }),
        ..caller(PROJECT, SESSION)
    };
    let own = surface(&family, &pipeline, SIX_WORDS, "task", SESSION).await;
    assert_eq!(ids(own.as_ref()), vec![LIGHTHOUSE]);
    assert_eq!(
        surface(&family, &pipeline, SIX_WORDS, "task", OTHER_SESSION).await,
        Some(empty("task"))
    );

    execute(
        &db,
        format!("UPDATE sessions SET project_id = '{TOKEN_PROJECT}' WHERE id = '{SESSION}'"),
    )
    .await;
    let query = "The other lighthouse";
    let ordinary = surface(&family, &caller(PROJECT, SESSION), query, "task", SESSION).await;
    assert_eq!(ids(ordinary.as_ref()), vec![ELSEWHERE]);
    assert_eq!(
        surface(&family, &pipeline, query, "task", SESSION).await,
        Some(empty("task"))
    );
}
