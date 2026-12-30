//! `get_memory` through the isolated Memory fixture.
//!
//! Python's tool is src/gobby/mcp_proxy/tools/memory.py:356-425. Named native differences: a
//! fault answers fixed text; a caller without a verified identity is refused, daemon-owned work
//! included; a session or agent that names another session is answered and counted, with
//! nothing recorded on that session, where Python records the fetch on it; `#N` names a session
//! of the caller's project, where Python records nothing for it; and a session id prefix names
//! no session, where Python resolves it.

use gobby_core::{
    mcp::{LauncherScope, ToolCaller, ToolContext},
    postgres::connect_readwrite_without_grant,
    route_family::RouteFamily,
};
use gobby_memory::MemoryFamily;
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};

use super::{context, database, execute, pool};

const OK: &str = include_str!("../../../tests/contracts/v3/memory_mcp_get_memory_ok.json");
const ABSENT: &str = include_str!("../../../tests/contracts/v3/memory_mcp_get_memory_absent.json");
const OK_SEED: &str =
    include_str!("../../../tests/contracts/v3/seeds/memory_mcp_get_memory_ok.sql");
const FAULT_SEED: &str =
    include_str!("../../../tests/contracts/v3/seeds/memory_mcp_get_memory_internal_error.sql");

const USER: &str = "00000000-0000-4000-8000-00000000a5a1";
const MACHINE: &str = "00000000-0000-4000-8000-00000000a5b1";

/// The recorded case's project, which the caller's claims name.
const PROJECT: &str = "104d557a-790e-509b-9c4d-7123a700d558";
const ELSEWHERE: &str = "00000000-0000-4000-8000-00000000a5c2";
const FAULT_PROJECT: &str = "82f6610c-bcba-5630-bc18-0a006e4199eb";

/// The calling session, `#5` of its project.
const SESSION: &str = "00000000-0000-4000-8000-00000000a5d1";
/// Another session of the same project, `#6`.
const OTHER_SESSION: &str = "00000000-0000-4000-8000-00000000a5d2";
/// A session of another project, `get elsewhere#7`.
const FAR_SESSION: &str = "00000000-0000-4000-8000-00000000a5d3";
const UNKNOWN_SESSION: &str = "00000000-0000-4000-8000-00000000a5d9";

/// The recorded case's memory.
const MEMORY: &str = "5093aa33-8704-58d4-941d-a4961d1b88d2";
const FAULT_MEMORY: &str = "53d9f7a7-2469-547d-9b90-8e6307019788";
const GLOBAL: &str = "00000000-0000-4000-8000-00000000a501";
const FOREIGN: &str = "00000000-0000-4000-8000-00000000a502";
const DELETED: &str = "00000000-0000-4000-8000-00000000a503";
const TWINS: [&str; 2] = [
    "1234abcd-0000-4000-8000-000000000001",
    "1234abcd-0000-4000-8000-000000000002",
];

fn session_caller() -> ToolContext {
    ToolContext {
        session_id: Some(SESSION.into()),
        project_id: Some(PROJECT.into()),
        caller: Some(ToolCaller::Session {
            session_id: SESSION.into(),
            user_id: Some(USER.into()),
            project_id: PROJECT.into(),
        }),
        ..ToolContext::default()
    }
}

/// An agent bearer dispatched for another session than the one its verified claims name.
fn agent_caller() -> ToolContext {
    ToolContext {
        session_id: Some(OTHER_SESSION.into()),
        caller: Some(ToolCaller::Agent {
            session_id: SESSION.into(),
            user_id: Some(USER.into()),
            project_id: PROJECT.into(),
            agent_run_id: None,
        }),
        ..session_caller()
    }
}

/// A recording's reply, flattened as the fixture answers it.
fn recorded_reply(recording: &str) -> Value {
    let mut recording: Value = serde_json::from_str(recording).expect("recording");
    let mut reply = recording["response"].take();
    let fields = reply.as_object_mut().expect("recorded response");
    if let Some(Value::Object(result)) = fields.remove("result") {
        fields.extend(result);
    }
    reply
}

/// The recorded memory as a fetch answers it after `accesses` earlier ones.
fn fetched(accesses: i64) -> Value {
    let mut reply = recorded_reply(OK);
    reply["memory"]["access_count"] = json!(accesses);
    reply
}

fn refused(error: &str) -> Value {
    json!({"success": false, "error": error})
}

fn record(memory: &str, task: Option<&str>) -> Value {
    json!({"memory_id": memory, "task_id": task})
}

async fn seeded() -> (RunDatabase, MemoryFamily) {
    let db = database(false).await;
    let [first, second] = TWINS;
    execute(
        &db,
        format!(
            "INSERT INTO projects (id, name) VALUES
                ('{PROJECT}', 'get memory'), ('{ELSEWHERE}', 'get elsewhere'),
                ('{FAULT_PROJECT}', 'get fault');
             INSERT INTO users (id, email, name, password_hash)
                VALUES ('{USER}', 'get@example.test', 'get', 'get');
             INSERT INTO machines (id, hostname, owner_user_id)
                VALUES ('{MACHINE}', 'get-host', '{USER}');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num) VALUES
                ('{SESSION}', 'get-own', '{MACHINE}', 'claude', '{PROJECT}', 5),
                ('{OTHER_SESSION}', 'get-other', '{MACHINE}', 'claude', '{PROJECT}', 6),
                ('{FAR_SESSION}', 'get-far', '{MACHINE}', 'claude', '{ELSEWHERE}', 7);
             {OK_SEED}
             {FAULT_SEED}
             INSERT INTO memories (id, project_id, is_global, memory_type, content, tags, deleted_at)
             VALUES
                ('{GLOBAL}', '{ELSEWHERE}', true, 'fact', 'Shared heron tally.', '[]'::jsonb, NULL),
                ('{FOREIGN}', '{ELSEWHERE}', false, 'fact', 'Distant marmot den.', '[]'::jsonb, NULL),
                ('{DELETED}', '{PROJECT}', false, 'fact', 'Retired quokka count.', '[]'::jsonb, now()),
                ('{first}', '{PROJECT}', false, 'fact', 'First twin.', '[]'::jsonb, NULL),
                ('{second}', '{PROJECT}', false, 'fact', 'Second twin.', '[]'::jsonb, NULL);"
        ),
    )
    .await;
    let family = MemoryFamily::record_fixture();
    RouteFamily::<()>::start(&family, &context(pool(db.url())))
        .await
        .expect("bind the isolated get_memory fixture");
    (db, family)
}

#[tokio::test]
async fn related_memories_uses_the_verified_project_for_confined_callers() {
    let (_db, family) = seeded().await;
    let operator = ToolContext {
        caller: Some(ToolCaller::ApiKey {
            user_id: USER.into(),
        }),
        ..ToolContext::default()
    };
    let reply = family
        .dispatch_related_memories(&operator, json!({"memory_id": FOREIGN}))
        .await
        .expect("unbound operator can read the foreign record");
    assert_eq!(reply["memory_id"], FOREIGN);
    let reply = family
        .dispatch_related_memories(&operator, json!({"memory_id": MEMORY}))
        .await
        .expect("unbound operator can read the local fixture record");
    assert_eq!(reply["memory_id"], MEMORY);

    for mut caller in [session_caller(), agent_caller()] {
        for project in [None, Some("invalid"), Some(ELSEWHERE), Some(PROJECT)] {
            caller.project_id = project.map(str::to_owned);
            let reply = family
                .dispatch_related_memories(&caller, json!({"memory_id": MEMORY}))
                .await
                .unwrap_or_else(|error| panic!("dispatch project {project:?}: {error:?}"));
            assert_eq!(reply["memory_id"], MEMORY, "dispatch project {project:?}");
            let unavailable = family
                .dispatch_related_memories(&caller, json!({"memory_id": FOREIGN}))
                .await
                .expect("a lookup outside the verified project answers as missing");
            assert_eq!(unavailable, refused(&format!("Memory {FOREIGN} not found")));
        }
    }
}

async fn fetch(
    family: &MemoryFamily,
    caller: &ToolContext,
    memory: &str,
    session: &str,
) -> Option<Value> {
    family
        .write_tool_fixture(
            "get_memory",
            caller,
            json!({"memory_id": memory, "session_id": session}),
        )
        .await
}

/// The JSON text `sql` selects in its one row and column, or `None` without a row.
async fn selected(db: &RunDatabase, sql: String) -> Option<Value> {
    let url = db.url().to_owned();
    tokio::task::spawn_blocking(move || {
        connect_readwrite_without_grant(&url)
            .expect("open private test database")
            .query_opt(&sql, &[])
            .expect("read stored state")
            .map(|row| serde_json::from_str(&row.get::<_, String>(0)).expect("stored JSON"))
    })
    .await
    .expect("read stored state")
}

async fn access_count(db: &RunDatabase, memory: &str) -> Option<Value> {
    selected(
        db,
        format!("SELECT access_count::text FROM memories WHERE id = '{memory}'"),
    )
    .await
}

async fn variables(db: &RunDatabase, session: &str) -> Option<Value> {
    selected(
        db,
        format!("SELECT variables::text FROM session_variables WHERE session_id = '{session}'"),
    )
    .await
}

/// The session's `accessed_memory_ids`, or null when it has no variables.
async fn records(db: &RunDatabase, session: &str) -> Value {
    variables(db, session)
        .await
        .map_or(Value::Null, |variables| {
            variables["accessed_memory_ids"].clone()
        })
}

#[tokio::test]
async fn get_memory_records_access() {
    let (db, family) = seeded().await;
    let [older, newest, unrelated, closed] = [
        "00000000-0000-4000-8000-00000000a5e1",
        "00000000-0000-4000-8000-00000000a5e2",
        "00000000-0000-4000-8000-00000000a5e3",
        "00000000-0000-4000-8000-00000000a5e4",
    ];
    // The caller's newest open claim is in another project: Python lists a session's claims
    // without a project filter. Another session's claim and the caller's closed one are newer
    // still.
    execute(
        &db,
        format!(
            "INSERT INTO tasks (id, project_id, title, seq_num, claimed_by_session_id, updated_at,
                                closed_at, closed_reason)
             VALUES
                ('{older}', '{PROJECT}', 'Older claim', 1, '{SESSION}', '2026-01-01T00:00:00Z',
                 NULL, NULL),
                ('{newest}', '{ELSEWHERE}', 'Newest claim', 1, '{SESSION}', '2026-01-02T00:00:00Z',
                 NULL, NULL),
                ('{unrelated}', '{PROJECT}', 'Not theirs', 2, '{OTHER_SESSION}',
                 '2026-01-03T00:00:00Z', NULL, NULL),
                ('{closed}', '{PROJECT}', 'Closed claim', 3, '{SESSION}', '2026-01-04T00:00:00Z',
                 '2026-01-04T00:00:00Z', 'fixture');"
        ),
    )
    .await;
    let caller = session_caller();

    // Each reply carries the count from before its own fetch, and two fetches in a row both
    // count: Python debounces only surfaced counts.
    assert_eq!(
        fetch(&family, &caller, MEMORY, SESSION).await,
        Some(recorded_reply(OK))
    );
    assert_eq!(
        fetch(&family, &caller, MEMORY, SESSION).await,
        Some(fetched(1))
    );
    assert_eq!(
        selected(
            &db,
            format!(
                "SELECT jsonb_build_object(
                     'access_count', access_count,
                     'stamped', last_accessed_at IS NOT NULL,
                     'surfaced_count', surfaced_count,
                     'edited', updated_at <> '2026-01-01T00:00:00Z'
                 )::text FROM memories WHERE id = '{MEMORY}'"
            )
        )
        .await,
        Some(json!({"access_count": 2, "stamped": true, "surfaced_count": 0, "edited": false}))
    );
    assert_eq!(
        records(&db, SESSION).await,
        json!([record(MEMORY, Some(newest))])
    );

    let absent = "00000000-0000-4000-8000-00000000dead";
    assert_eq!(
        fetch(&family, &caller, absent, SESSION).await,
        Some(recorded_reply(ABSENT))
    );
    assert_eq!(
        records(&db, SESSION).await,
        json!([record(MEMORY, Some(newest))])
    );
}

#[tokio::test]
async fn get_memory_keeps_a_bounded_record() {
    let (db, family) = seeded().await;
    execute(
        &db,
        format!(
            "INSERT INTO session_variables (session_id, variables)
             SELECT '{SESSION}', jsonb_build_object('kept', 'as is', 'accessed_memory_ids',
                 jsonb_agg(jsonb_build_object('memory_id', 'm' || n, 'task_id', NULL) ORDER BY n))
             FROM generate_series(1, 1000) AS n;
             INSERT INTO session_variables (session_id, variables)
             VALUES ('{OTHER_SESSION}', '{{\"accessed_memory_ids\": \"no list\"}}');"
        ),
    )
    .await;
    let caller = session_caller();

    // Two new records push out the two oldest, and fetching the first again moves its record
    // to the end. A session without a claim records no task.
    for memory in [MEMORY, GLOBAL, MEMORY] {
        let reply = fetch(&family, &caller, memory, SESSION).await;
        assert_eq!(
            reply.as_ref().map(|reply| &reply["memory"]["id"]),
            Some(&json!(memory))
        );
    }
    let stored = variables(&db, SESSION).await.expect("stored variables");
    assert_eq!(stored["kept"], "as is");
    let kept = stored["accessed_memory_ids"].as_array().expect("records");
    assert_eq!(kept.len(), 1000);
    assert_eq!(kept.first(), Some(&record("m3", None)));
    assert_eq!(
        kept[998..],
        [record(GLOBAL, None), record(MEMORY, None)],
        "the newest records come last"
    );

    // A stored value that is no list is replaced.
    let other = ToolContext {
        caller: Some(ToolCaller::Session {
            session_id: OTHER_SESSION.into(),
            user_id: Some(USER.into()),
            project_id: PROJECT.into(),
        }),
        ..session_caller()
    };
    assert_eq!(
        fetch(&family, &other, MEMORY, OTHER_SESSION).await,
        Some(fetched(2))
    );
    assert_eq!(
        records(&db, OTHER_SESSION).await,
        json!([record(MEMORY, None)])
    );
}

#[tokio::test]
async fn get_memory_resolves_references_in_the_callers_reach() {
    let (db, family) = seeded().await;
    let caller = session_caller();

    // A unique prefix, and another project's global memory.
    assert_eq!(
        fetch(&family, &caller, "5093aa33", SESSION).await,
        Some(fetched(0))
    );
    let global = fetch(&family, &caller, GLOBAL, SESSION)
        .await
        .expect("global memory reply");
    assert_eq!(global["memory"]["content"], "Shared heron tally.");
    assert_eq!(global["memory"]["project_id"], ELSEWHERE);

    let ambiguous = fetch(&family, &caller, "1234abcd", SESSION)
        .await
        .expect("ambiguous reply");
    let message = ambiguous["error"].as_str().expect("ambiguity message");
    assert!(message.starts_with("Memory reference '1234abcd' is ambiguous; candidates: "));
    assert!(TWINS.iter().all(|twin| message.contains(twin)));

    // The verified claims set the reach; the project a call is dispatched for does not.
    let dispatched_elsewhere = ToolContext {
        project_id: Some(ELSEWHERE.into()),
        ..session_caller()
    };
    for (caller, memory) in [
        (&caller, FOREIGN),
        (&dispatched_elsewhere, FOREIGN),
        (&caller, DELETED),
    ] {
        assert_eq!(
            fetch(&family, caller, memory, SESSION).await,
            Some(refused(&format!("Memory {memory} not found")))
        );
    }

    for memory in [FOREIGN, DELETED, TWINS[0], TWINS[1]] {
        assert_eq!(access_count(&db, memory).await, Some(json!(0)), "{memory}");
    }
    assert_eq!(
        records(&db, SESSION).await,
        json!([record(MEMORY, None), record(GLOBAL, None)])
    );
}

#[tokio::test]
async fn get_memory_records_only_on_the_calling_session() {
    let (db, family) = seeded().await;
    let untouched = json!({"accessed_memory_ids": [record("earlier", None)], "kept": true});
    execute(
        &db,
        format!(
            "INSERT INTO session_variables (session_id, variables)
             VALUES ('{OTHER_SESSION}', '{untouched}');"
        ),
    )
    .await;

    // Another session, by id, `#N` or `project#N`, and a reference that names none get the same
    // reply, and nothing is recorded anywhere.
    let mut accesses = 0;
    for caller in [session_caller(), agent_caller()] {
        for session in [
            OTHER_SESSION,
            "#6",
            "get elsewhere#7",
            UNKNOWN_SESSION,
            "#999",
            "",
        ] {
            assert_eq!(
                fetch(&family, &caller, MEMORY, session).await,
                Some(fetched(accesses)),
                "{session}"
            );
            accesses += 1;
        }
    }
    assert_eq!(variables(&db, SESSION).await, None);
    assert_eq!(variables(&db, OTHER_SESSION).await, Some(untouched));
    assert_eq!(variables(&db, FAR_SESSION).await, None);

    // The caller's own session records under any reference that names it.
    for caller in [session_caller(), agent_caller()] {
        assert_eq!(
            fetch(&family, &caller, MEMORY, "#5").await,
            Some(fetched(accesses))
        );
        accesses += 1;
    }
    assert_eq!(records(&db, SESSION).await, json!([record(MEMORY, None)]));

    // An API key names any session it can resolve, as in Python.
    let api_key = ToolContext {
        caller: Some(ToolCaller::ApiKey {
            user_id: USER.into(),
        }),
        ..session_caller()
    };
    assert_eq!(
        fetch(&family, &api_key, MEMORY, OTHER_SESSION).await,
        Some(fetched(accesses))
    );
    accesses += 1;
    assert_eq!(
        records(&db, OTHER_SESSION).await,
        json!([record("earlier", None), record(MEMORY, None)])
    );

    // Without a verified identity nothing is read or counted.
    let unverified = ToolContext {
        caller: None,
        ..session_caller()
    };
    let daemon_owned = ToolContext {
        caller: Some(ToolCaller::DaemonOwned {
            launcher: LauncherScope::bound(Some(USER.into())),
        }),
        ..session_caller()
    };
    for caller in [unverified, daemon_owned] {
        assert_eq!(
            fetch(&family, &caller, MEMORY, SESSION).await,
            Some(refused("Memory tools require a verified caller"))
        );
    }
    assert_eq!(access_count(&db, MEMORY).await, Some(json!(accesses)));
}

#[tokio::test]
async fn get_memory_answers_a_fault_without_store_text() {
    let (db, family) = seeded().await;
    let caller = ToolContext {
        project_id: Some(FAULT_PROJECT.into()),
        caller: Some(ToolCaller::Session {
            session_id: SESSION.into(),
            user_id: Some(USER.into()),
            project_id: FAULT_PROJECT.into(),
        }),
        ..session_caller()
    };
    assert_eq!(
        fetch(&family, &caller, FAULT_MEMORY, SESSION).await,
        Some(refused("Internal server error"))
    );
    assert_eq!(access_count(&db, FAULT_MEMORY).await, Some(json!(0)));
    assert_eq!(variables(&db, SESSION).await, None);
}
