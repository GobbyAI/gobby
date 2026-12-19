//! Post-close memory review through the isolated Memory fixture.
//!
//! Python's tool is src/gobby/mcp_proxy/tools/memory_review.py:130-288. Each case below owns a
//! project whose one closed task is `#1`, so the task reference resolves in the caller's
//! project as Python's does. Named native differences: a search fault answers a fixed tail,
//! never the store's text; a caller that is not a session bearer has no session identity; a
//! task of another project is not found unless the caller's own descendant owns it, where
//! Python also admits one an operator coordinator reviews.

use gobby_core::{postgres::connect_readwrite_without_grant, route_family::RouteFamily};
use gobby_memory::MemoryFamily;
use serde_json::{Value, json};

use super::{context, database, execute, pool};

const REVIEW: &str = "review_task_memories";
const BY_CALLER: &str = include_str!(
    "../../../tests/contracts/v3/memory_mcp_review_task_memories_closed_by_caller.json"
);
const BY_DESCENDANT: &str = include_str!(
    "../../../tests/contracts/v3/memory_mcp_review_task_memories_closed_by_descendant.json"
);
const BY_ANCESTOR: &str = include_str!(
    "../../../tests/contracts/v3/memory_mcp_review_task_memories_closed_by_ancestor.json"
);
const BY_UNRELATED: &str = include_str!(
    "../../../tests/contracts/v3/memory_mcp_review_task_memories_closed_by_unrelated_session.json"
);
const WITHOUT_SESSION: &str = include_str!(
    "../../../tests/contracts/v3/memory_mcp_review_task_memories_closed_without_session.json"
);
const INTERNAL_ERROR: &str =
    include_str!("../../../tests/contracts/v3/memory_mcp_review_task_memories_internal_error.json");

const USER: &str = "00000000-0000-4000-8000-00000000f5a1";
const MACHINE: &str = "00000000-0000-4000-8000-00000000f5b1";
const SUMMARY: &str = "Synthetic corpus change summary.";
/// `closed_at` of every seeded task, as Python's `isoformat()` renders it in a closure id.
const CLOSED_AT: &str = "2026-01-01T00:05:00+00:00";

/// The deterministic task id a recording's `result.task_id` names.
fn recorded_task(recording: &str) -> String {
    let recording: Value = serde_json::from_str(recording).expect("recording");
    recording["response"]["result"]["task_id"]
        .as_str()
        .expect("recorded task id")
        .to_owned()
}

/// A recording's reply, flattened as the fixture answers it.
fn recorded_reply(recording: &str) -> Value {
    let recording: Value = serde_json::from_str(recording).expect("recording");
    let response = &recording["response"];
    match response.get("result") {
        Some(result) => {
            let mut reply = json!({"success": true});
            reply
                .as_object_mut()
                .expect("reply object")
                .extend(result.as_object().expect("recorded result").clone());
            reply
        }
        None => response.clone(),
    }
}

fn uuid(tag: u32) -> String {
    format!("00000000-0000-4000-8000-0000000f{tag:04x}")
}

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

/// One case's project, its sessions (each `(id, parent)`), and its closed task `#1`.
struct Case<'a> {
    project: &'a str,
    sessions: &'a [(&'a str, Option<&'a str>)],
    task: &'a str,
    title: &'a str,
    closed_by: Option<&'a str>,
}

impl Case<'_> {
    fn sql(&self) -> String {
        let sessions: Vec<String> = self
            .sessions
            .iter()
            .map(|(id, _)| {
                format!(
                    "('{id}', 'review-{id}', '{MACHINE}', 'claude', '{project}')",
                    project = self.project
                )
            })
            .collect();
        let parents: String = self
            .sessions
            .iter()
            .filter_map(|(id, parent)| {
                parent.map(|parent| {
                    format!("UPDATE sessions SET parent_session_id = '{parent}' WHERE id = '{id}';")
                })
            })
            .collect();
        let closed_by = self
            .closed_by
            .map_or_else(|| "NULL".to_owned(), |session| format!("'{session}'"));
        format!(
            "INSERT INTO projects (id, name) VALUES ('{project}', 'review {project}');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id)
                VALUES {sessions};
             {parents}
             INSERT INTO tasks (id, project_id, title, priority, task_type, review_status,
                                category, review_fail_count, seq_num, path_cache, closed_reason,
                                closed_at, closed_in_session_id, created_at, updated_at)
                VALUES ('{task}', '{project}', '{title}', 2, 'task', 'valid', 'code', 0, 1, '1',
                        'done', '2026-01-01T00:05:00Z', {closed_by}, '2026-01-01T00:00:00Z',
                        '2026-01-01T00:05:00Z');",
            project = self.project,
            sessions = sessions.join(", "),
            task = self.task,
            title = self.title,
        )
    }
}

async fn identities(db: &gobby_test_support::database::RunDatabase) {
    execute(
        db,
        format!(
            "INSERT INTO users (id, email, name, password_hash)
                VALUES ('{USER}', 'review@example.test', 'review', 'review');
             INSERT INTO machines (id, hostname, owner_user_id)
                VALUES ('{MACHINE}', 'review-host', '{USER}');"
        ),
    )
    .await;
}

async fn started(db: &gobby_test_support::database::RunDatabase) -> MemoryFamily {
    let family = MemoryFamily::record_fixture();
    RouteFamily::<()>::start(&family, &context(pool(db.url())))
        .await
        .expect("bind isolated review fixture");
    family
}

async fn review(
    family: &MemoryFamily,
    context: &gobby_core::mcp::ToolContext,
    task: &str,
    summary: &str,
    session: &str,
) -> Option<Value> {
    family
        .write_tool_fixture(
            REVIEW,
            context,
            json!({"task_id": task, "changes_summary": summary, "session_id": session}),
        )
        .await
}

fn candidates(reply: Option<&Value>) -> Vec<(String, String)> {
    reply
        .and_then(|reply| reply["candidates"].as_array())
        .map_or_else(Vec::new, |rows| {
            rows.iter()
                .map(|row| {
                    (
                        row["id"].as_str().unwrap_or_default().to_owned(),
                        row["source"].as_str().unwrap_or_default().to_owned(),
                    )
                })
                .collect()
        })
}

#[tokio::test]
async fn review_task_memories_matches_recorded_closures() {
    let db = database(true).await;
    identities(&db).await;
    let (caller_project, descendant_project) = (uuid(0x101), uuid(0x102));
    let (caller_session, parent_session, child_session) = (uuid(0x201), uuid(0x202), uuid(0x203));
    let by_caller = recorded_task(BY_CALLER);
    let by_descendant = recorded_task(BY_DESCENDANT);
    for case in [
        Case {
            project: &caller_project,
            sessions: &[(&caller_session, None)],
            task: &by_caller,
            title: "Synthetic closed corpus task",
            closed_by: Some(&caller_session),
        },
        Case {
            project: &descendant_project,
            sessions: &[
                (&parent_session, None),
                (&child_session, Some(&parent_session)),
            ],
            task: &by_descendant,
            title: "Synthetic closed corpus task",
            closed_by: Some(&child_session),
        },
    ] {
        execute(&db, case.sql()).await;
    }
    let family = started(&db).await;

    assert_eq!(
        review(
            &family,
            &caller(&caller_project, &caller_session),
            "#1",
            SUMMARY,
            &caller_session
        )
        .await,
        Some(recorded_reply(BY_CALLER))
    );
    assert_eq!(
        review(
            &family,
            &caller(&descendant_project, &parent_session),
            "#1",
            SUMMARY,
            &parent_session
        )
        .await,
        Some(recorded_reply(BY_DESCENDANT))
    );
}

#[tokio::test]
async fn review_task_memories_refuses_foreign_closures() {
    let db = database(true).await;
    identities(&db).await;
    let (ancestor_project, unrelated_project, none_project) =
        (uuid(0x111), uuid(0x112), uuid(0x113));
    let (parent, child) = (uuid(0x211), uuid(0x212));
    let (lone, other) = (uuid(0x213), uuid(0x214));
    let quiet = uuid(0x215);
    let tasks = (uuid(0x311), uuid(0x312), uuid(0x313));
    for case in [
        // The caller's own parent closed it: an ancestor is not a descendant.
        Case {
            project: &ancestor_project,
            sessions: &[(&parent, None), (&child, Some(&parent))],
            task: &tasks.0,
            title: "Synthetic closed corpus task",
            closed_by: Some(&parent),
        },
        Case {
            project: &unrelated_project,
            sessions: &[(&lone, None), (&other, None)],
            task: &tasks.1,
            title: "Synthetic closed corpus task",
            closed_by: Some(&other),
        },
        Case {
            project: &none_project,
            sessions: &[(&quiet, None)],
            task: &tasks.2,
            title: "Synthetic closed corpus task",
            closed_by: None,
        },
    ] {
        execute(&db, case.sql()).await;
    }
    let family = started(&db).await;

    for (recording, project, session) in [
        (BY_ANCESTOR, &ancestor_project, &child),
        (BY_UNRELATED, &unrelated_project, &lone),
        (WITHOUT_SESSION, &none_project, &quiet),
    ] {
        assert_eq!(
            review(&family, &caller(project, session), "#1", SUMMARY, session).await,
            Some(recorded_reply(recording)),
            "{session}"
        );
    }
}

/// A task of the caller's own project named by the project's id, `<project-uuid>#N`, resolves
/// with no descendant check (lifecycle_access.py:109-126). The review then answers as it does
/// for `#N`: its closer check still runs.
#[tokio::test]
async fn review_task_memories_resolves_its_own_project_named_by_id() {
    let db = database(true).await;
    identities(&db).await;
    let (caller_project, unrelated_project) = (uuid(0x171), uuid(0x172));
    let (closer, lone, other) = (uuid(0x271), uuid(0x272), uuid(0x273));
    let (by_caller, by_unrelated) = (recorded_task(BY_CALLER), uuid(0x391));
    for case in [
        Case {
            project: &caller_project,
            sessions: &[(&closer, None)],
            task: &by_caller,
            title: "Synthetic closed corpus task",
            closed_by: Some(&closer),
        },
        Case {
            project: &unrelated_project,
            sessions: &[(&lone, None), (&other, None)],
            task: &by_unrelated,
            title: "Synthetic closed corpus task",
            closed_by: Some(&other),
        },
    ] {
        execute(&db, case.sql()).await;
    }
    let family = started(&db).await;

    for (recording, project, session) in [
        (BY_CALLER, &caller_project, &closer),
        (BY_UNRELATED, &unrelated_project, &lone),
    ] {
        let task = format!("{project}#1");
        assert_eq!(
            review(&family, &caller(project, session), &task, SUMMARY, session).await,
            Some(recorded_reply(recording)),
            "{task}"
        );
    }
}

/// Python admits another project's task that the caller's own descendant closed
/// (lifecycle_access.py:92-158), then reviews it in the task's project (memory_review.py:225).
/// The caller and the owner must be stored on this machine, the task's project must have a
/// session here, the caller's claims must name its stored project, and the owner must descend
/// from the caller. Without all of these the task is not found.
#[tokio::test]
async fn review_task_memories_admits_a_foreign_closure_its_descendant_owns() {
    let db = database(true).await;
    identities(&db).await;
    let (project, foreign, quiet) = (uuid(0x161), uuid(0x162), uuid(0x163));
    let (reviewer, child, stranger) = (uuid(0x261), uuid(0x262), uuid(0x263));
    let (grandchild, remote_child, ancestor) = (uuid(0x264), uuid(0x265), uuid(0x266));
    let (cycle_a, cycle_b) = (uuid(0x267), uuid(0x268));
    let (remote_reviewer, remote_reviewers_child) = (uuid(0x269), uuid(0x26a));
    // A child in the reviewer's own project, and the quiet project's only session.
    let (local_child, quiet_remote) = (uuid(0x26b), uuid(0x26c));
    let (own, by_child) = (uuid(0x361), uuid(0x362));
    let remote = uuid(0x461);
    execute(
        &db,
        Case {
            project: &project,
            sessions: &[(&reviewer, None)],
            task: &own,
            title: "Own",
            closed_by: Some(&reviewer),
        }
        .sql(),
    )
    .await;
    execute(
        &db,
        Case {
            project: &foreign,
            sessions: &[(&child, Some(&reviewer)), (&stranger, None)],
            task: &by_child,
            title: "Closed by the child",
            closed_by: Some(&child),
        }
        .sql(),
    )
    .await;
    let sessions: Vec<String> = [
        (&grandchild, MACHINE, &foreign, Some(&child)),
        (&remote_child, &remote, &foreign, Some(&reviewer)),
        (&ancestor, MACHINE, &foreign, None),
        (&cycle_a, MACHINE, &foreign, None),
        (&cycle_b, MACHINE, &foreign, Some(&cycle_a)),
        (&remote_reviewer, &remote, &project, None),
        (
            &remote_reviewers_child,
            MACHINE,
            &foreign,
            Some(&remote_reviewer),
        ),
        (&local_child, MACHINE, &project, Some(&reviewer)),
        (&quiet_remote, &remote, &quiet, None),
    ]
    .into_iter()
    .map(|(id, machine, project, parent)| {
        let parent = parent.map_or_else(|| "NULL".to_owned(), |parent| format!("'{parent}'"));
        format!("('{id}', 'review-{id}', '{machine}', 'claude', '{project}', {parent})")
    })
    .collect();
    // Each task's number, project, closer, and the column that names the child as its owner.
    let seeded = [
        (2, &foreign, &stranger, None),
        (3, &foreign, &remote_child, None),
        (4, &foreign, &reviewer, None),
        (5, &foreign, &ancestor, None),
        (6, &foreign, &cycle_a, None),
        (7, &foreign, &remote_reviewers_child, None),
        (8, &foreign, &grandchild, None),
        (9, &foreign, &stranger, Some("claimed_by_session_id")),
        (10, &foreign, &stranger, Some("created_in_session_id")),
        (11, &foreign, &stranger, Some("delegated_by_session_id")),
        (12, &quiet, &local_child, None),
    ];
    let task_id = |number: u32| uuid(0x370 + number);
    let tasks: String = seeded
        .into_iter()
        .map(|(number, project, closer, owner)| {
            let id = task_id(number);
            let owned = owner.map_or_else(String::new, |column| {
                format!("UPDATE tasks SET {column} = '{child}' WHERE id = '{id}';")
            });
            format!(
                "INSERT INTO tasks (id, project_id, title, priority, task_type, review_status,
                                    category, review_fail_count, seq_num, path_cache,
                                    closed_reason, closed_at, closed_in_session_id, created_at,
                                    updated_at)
                    VALUES ('{id}', '{project}', 'Foreign', 2, 'task', 'valid', 'code', 0,
                            {number}, '{number}', 'done', '2026-01-01T00:05:00Z', '{closer}',
                            '2026-01-01T00:00:00Z', '2026-01-01T00:05:00Z');
                 {owned}"
            )
        })
        .collect();
    execute(
        &db,
        format!(
            "INSERT INTO machines (id, hostname, owner_user_id)
                VALUES ('{remote}', 'review-remote', '{USER}');
             INSERT INTO projects (id, name) VALUES ('{quiet}', 'review {quiet}');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id,
                                   parent_session_id)
                VALUES {sessions};
             UPDATE sessions SET parent_session_id = '{cycle_b}' WHERE id = '{cycle_a}';
             UPDATE sessions SET parent_session_id = '{ancestor}' WHERE id = '{reviewer}';
             {tasks}",
            sessions = sessions.join(", "),
        ),
    )
    .await;
    let family = started(&db).await;
    let calls_from = |project: &str, session: &str| gobby_core::mcp::ToolContext {
        machine_id: Some(MACHINE.into()),
        ..caller(project, session)
    };
    let context = calls_from(&project, &reviewer);

    // The last row's claims name a project other than the reviewer's stored one.
    for (context, session, task) in [
        (&context, &reviewer, task_id(2)),
        (&context, &reviewer, format!("{foreign}#2")),
        (&context, &reviewer, task_id(3)),
        (&context, &reviewer, task_id(4)),
        (&context, &reviewer, task_id(5)),
        (&context, &reviewer, task_id(6)),
        (&context, &reviewer, task_id(12)),
        (
            &calls_from(&project, &remote_reviewer),
            &remote_reviewer,
            task_id(7),
        ),
        (&calls_from(&quiet, &reviewer), &reviewer, by_child.clone()),
    ] {
        assert_eq!(
            review(&family, context, &task, SUMMARY, session).await,
            Some(json!({
                "success": false,
                "error": "task_not_found",
                "message": format!(
                    "Could not resolve task '{task}' in the calling session's project."
                ),
            })),
            "{task}"
        );
    }
    for (task, id, task_ref) in [
        (by_child.clone(), by_child.clone(), "#1"),
        (format!("review {foreign}#1"), by_child.clone(), "#1"),
        (task_id(8), task_id(8), "#8"),
    ] {
        let reply = review(&family, &context, &task, SUMMARY, &reviewer)
            .await
            .expect("reply");
        assert_eq!(reply["success"], true, "{task}: {reply}");
        assert_eq!(reply["task_id"], id.as_str(), "{task}: {reply}");
        assert_eq!(reply["task_ref"], task_ref, "{task}: {reply}");
    }
    // Claiming, creating and delegating owners admit the task too, and the review's own
    // lineage check then refuses its closer (memory_review.py:203-223).
    for number in 9..=11 {
        let reply = review(&family, &context, &task_id(number), SUMMARY, &reviewer)
            .await
            .expect("reply");
        assert_eq!(
            reply["error"], "foreign_session_closure",
            "#{number}: {reply}"
        );
    }
}

#[tokio::test]
async fn review_task_memories_lists_accessed_memories_before_search_hits() {
    let db = database(true).await;
    identities(&db).await;
    let (project, elsewhere) = (uuid(0x121), uuid(0x122));
    let (reviewer, worker) = (uuid(0x221), uuid(0x222));
    let task = uuid(0x321);
    let other_task = uuid(0x322);
    let [
        first,
        untasked,
        foreign_task,
        closer,
        searched,
        distractor,
        stranger,
    ] = [0x401, 0x402, 0x403, 0x404, 0x405, 0x406, 0x407].map(uuid);
    execute(
        &db,
        Case {
            project: &project,
            sessions: &[(&reviewer, None), (&worker, Some(&reviewer))],
            task: &task,
            title: "Zephyr ledger",
            closed_by: Some(&worker),
        }
        .sql(),
    )
    .await;
    execute(
        &db,
        format!(
            "INSERT INTO projects (id, name) VALUES ('{elsewhere}', 'review elsewhere');
             INSERT INTO memories (id, project_id, memory_type, content, tags) VALUES
                ('{first}', '{project}', 'fact', 'The zephyr ledger balances nightly.', '[]'::jsonb),
                ('{untasked}', '{project}', 'fact', 'Quokka burrow count.', '[]'::jsonb),
                ('{foreign_task}', '{project}', 'fact', 'Pelican roost survey.', '[]'::jsonb),
                ('{closer}', '{project}', 'fact', 'Walrus colony census.', '[]'::jsonb),
                ('{searched}', '{project}', 'fact', 'Zephyr audits run weekly.', '[]'::jsonb),
                ('{distractor}', '{project}', 'fact', 'Marmot den mapping.', '[]'::jsonb),
                ('{stranger}', '{elsewhere}', 'fact', 'Heron nest tally.', '[]'::jsonb);
             INSERT INTO session_variables (session_id, variables) VALUES
                ('{reviewer}', jsonb_build_object('accessed_memory_ids', jsonb_build_array(
                    jsonb_build_object('memory_id', '{first}', 'task_id', '{task}'),
                    jsonb_build_object('memory_id', '{foreign_task}', 'task_id', '{other_task}'),
                    jsonb_build_object('memory_id', '{untasked}', 'task_id', NULL),
                    jsonb_build_object('memory_id', '{stranger}', 'task_id', '{task}'),
                    jsonb_build_object('memory_id', '{first}', 'task_id', '{task}')))),
                ('{worker}', jsonb_build_object('accessed_memory_ids', jsonb_build_array(
                    jsonb_build_object('memory_id', '{closer}', 'task_id', '{task}'),
                    jsonb_build_object('memory_id', '{untasked}'))));"
        ),
    )
    .await;
    let family = started(&db).await;

    let reply = review(
        &family,
        &caller(&project, &reviewer),
        "#1",
        "Rewired the zephyr reconciliation.",
        &reviewer,
    )
    .await;
    // The reviewer's fetches for the task or no task, then the closing worker's, each once;
    // another task's fetch and another project's memory are skipped. Search hits follow,
    // without repeating a listed memory.
    let accessed = |id: &str| (id.to_owned(), "accessed".to_owned());
    assert_eq!(
        candidates(reply.as_ref()),
        vec![
            accessed(&first),
            accessed(&untasked),
            accessed(&closer),
            (searched.clone(), "search".to_owned()),
        ]
    );
    assert_eq!(
        reply.as_ref().map(|reply| &reply["candidate_count"]),
        Some(&json!(4))
    );
    assert_eq!(
        reply.as_ref().map(|reply| &reply["source_task_id"]),
        Some(&json!(task))
    );
    let row = reply
        .as_ref()
        .and_then(|reply| reply["candidates"].as_array())
        .and_then(|rows| rows.first())
        .cloned();
    assert_eq!(
        row,
        Some(json!({
            "id": first, "content": "The zephyr ledger balances nightly.", "rationale": null,
            "type": "fact", "tags": [], "similarity": null, "source": "accessed"
        }))
    );
}

#[tokio::test]
async fn review_task_memories_searches_five_hits_at_most() {
    let db = database(true).await;
    identities(&db).await;
    let (project, session, task) = (uuid(0x131), uuid(0x231), uuid(0x331));
    execute(
        &db,
        Case {
            project: &project,
            sessions: &[(&session, None)],
            task: &task,
            title: "Calibration readings",
            closed_by: Some(&session),
        }
        .sql(),
    )
    .await;
    let readings: Vec<String> = (0..7)
        .map(|index| {
            format!(
                "('{}', '{project}', 'fact', 'Calibration reading number {index}', '[]'::jsonb)",
                uuid(0x410 + index)
            )
        })
        .collect();
    execute(
        &db,
        format!(
            "INSERT INTO memories (id, project_id, memory_type, content, tags) VALUES {};",
            readings.join(", ")
        ),
    )
    .await;
    let family = started(&db).await;

    let reply = review(
        &family,
        &caller(&project, &session),
        "#1",
        "Calibration reading",
        &session,
    )
    .await;
    let found = candidates(reply.as_ref());
    assert_eq!(found.len(), 5);
    assert!(found.iter().all(|(_, source)| source == "search"));
}

#[tokio::test]
async fn review_task_memories_records_the_review_and_releases_waiters() {
    let db = database(true).await;
    identities(&db).await;
    let (project, reviewer, waiter, task) = (uuid(0x141), uuid(0x241), uuid(0x242), uuid(0x341));
    let closure = format!("{task}:{CLOSED_AT}");
    let other = uuid(0x342);
    execute(
        &db,
        Case {
            project: &project,
            sessions: &[(&reviewer, None), (&waiter, None)],
            task: &task,
            title: "Queue release",
            closed_by: Some(&reviewer),
        }
        .sql(),
    )
    .await;
    execute(
        &db,
        format!(
            "INSERT INTO session_variables (session_id, variables) VALUES
                ('{reviewer}', jsonb_build_object('_memory_pending_task_reviews', jsonb_build_array(
                    jsonb_build_object('closure_id', '{closure}', 'task_id', '{task}',
                                       'task_ref', '#1'),
                    jsonb_build_object('closure_id', '{other}:x', 'task_id', '{other}',
                                       'task_ref', '#9')))),
                ('{waiter}', jsonb_build_object('_memory_pending_task_reviews', jsonb_build_array(
                    jsonb_build_object('closure_id', '{closure}', 'task_id', '{task}',
                                       'task_ref', '#1'))));"
        ),
    )
    .await;
    let family = started(&db).await;

    let reply = review(
        &family,
        &caller(&project, &reviewer),
        "#1",
        SUMMARY,
        &reviewer,
    )
    .await;
    assert_eq!(
        reply.as_ref().map(|reply| (
            &reply["pending_reviews_complete"],
            &reply["pending_reviews"]
        )),
        Some((
            &json!(false),
            &json!([{"task_id": other, "task_ref": "#9"}])
        ))
    );
    // The reviewer's record, and the waiter's acknowledgement of the same closure.
    let url = db.url().to_owned();
    let rows = tokio::task::spawn_blocking(move || {
        let mut connection =
            connect_readwrite_without_grant(&url).expect("open private test database");
        connection
            .query(
                "SELECT session_id::text, record->>'task_ref', record->>'reviewed_by_session_id',
                        (record->'candidate_ids')::text
                 FROM session_variables,
                      jsonb_array_elements(variables->'_memory_task_review_records') AS record
                 WHERE record->>'closure_id' = $1 ORDER BY session_id",
                &[&closure],
            )
            .expect("review records")
            .iter()
            .map(|row| {
                (
                    row.get::<_, String>(0),
                    row.get::<_, String>(1),
                    row.get::<_, String>(2),
                    row.get::<_, String>(3),
                )
            })
            .collect::<Vec<_>>()
    })
    .await
    .expect("read review records");
    assert_eq!(
        rows,
        vec![
            (
                reviewer.clone(),
                "#1".to_owned(),
                reviewer.clone(),
                "[]".to_owned()
            ),
            (
                waiter.clone(),
                "#1".to_owned(),
                reviewer.clone(),
                "[]".to_owned()
            ),
        ]
    );
}

#[tokio::test]
async fn review_task_memories_guards_its_inputs() {
    let db = database(true).await;
    identities(&db).await;
    let (project, other_project) = (uuid(0x151), uuid(0x152));
    let (session, other_session, peer) = (uuid(0x251), uuid(0x252), uuid(0x253));
    let unknown = uuid(0x259);
    let (task, other_task, open_task) = (uuid(0x351), uuid(0x352), uuid(0x353));
    execute(
        &db,
        Case {
            project: &project,
            sessions: &[(&session, None), (&peer, None)],
            task: &task,
            title: "Guarded",
            closed_by: Some(&session),
        }
        .sql(),
    )
    .await;
    execute(
        &db,
        Case {
            project: &other_project,
            sessions: &[(&other_session, None)],
            task: &other_task,
            title: "Elsewhere",
            closed_by: Some(&other_session),
        }
        .sql(),
    )
    .await;
    execute(
        &db,
        format!(
            "INSERT INTO tasks (id, project_id, title, priority, task_type, review_status,
                                category, review_fail_count, seq_num, path_cache, created_at,
                                updated_at)
                VALUES ('{open_task}', '{project}', 'Still open', 2, 'task', 'valid', 'code', 0,
                        2, '2', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');"
        ),
    )
    .await;
    let family = started(&db).await;
    let context = caller(&project, &session);
    let error = |code: &str, message: String| {
        Some(json!({"success": false, "error": code, "message": message}))
    };

    assert_eq!(
        review(&family, &context, "#1", "  ", &session).await,
        error(
            "blank_changes_summary",
            "changes_summary must describe the completed work before reviewing memories.".into()
        )
    );
    assert_eq!(
        review(&family, &context, "#1", SUMMARY, " ").await,
        error(
            "missing_session_identity",
            "review_task_memories requires the calling session identity.".into()
        )
    );
    // An explicit session that resolves nowhere (memory_review.py:163-168).
    assert_eq!(
        review(&family, &context, "#1", SUMMARY, &unknown).await,
        error(
            "missing_session_identity",
            format!("Could not resolve calling session '{unknown}'.")
        )
    );
    // Another session than the verified caller's names no task (memory_review.py:171-172).
    assert_eq!(
        review(&family, &context, "#1", SUMMARY, &peer).await,
        error("task_not_found", "Could not resolve task '#1'.".into())
    );
    // A caller that is not a session bearer has no session identity (named difference: Python
    // would act as the explicit session_id).
    let api_key = gobby_core::mcp::ToolContext {
        session_id: Some(session.clone()),
        project_id: Some(project.clone()),
        caller: Some(gobby_core::mcp::ToolCaller::ApiKey {
            user_id: USER.into(),
        }),
        ..gobby_core::mcp::ToolContext::default()
    };
    assert_eq!(
        review(&family, &api_key, "#1", SUMMARY, &session).await,
        error(
            "missing_session_identity",
            "review_task_memories requires the calling session identity.".into()
        )
    );
    // Another project's task, named by its UUID, is not found in the caller's project: Python's
    // CrossProjectTaskForbidden keeps the not-found contract (lifecycle_access.py:18-24).
    assert_eq!(
        review(&family, &context, &other_task, SUMMARY, &session).await,
        error(
            "task_not_found",
            format!("Could not resolve task '{other_task}' in the calling session's project.")
        )
    );
    assert_eq!(
        review(&family, &context, "#2", SUMMARY, &session).await,
        error("task_not_closed", "Task #2 is not closed.".into())
    );
}

#[tokio::test]
async fn review_task_memories_answers_a_search_fault_without_store_text() {
    let recording: Value = serde_json::from_str(INTERNAL_ERROR).expect("recording");
    let db = database(true).await;
    identities(&db).await;
    let (project, session, task, memory) = (uuid(0x161), uuid(0x261), uuid(0x361), uuid(0x461));
    execute(
        &db,
        Case {
            project: &project,
            sessions: &[(&session, None)],
            task: &task,
            title: "Synthetic closed corpus task",
            closed_by: Some(&session),
        }
        .sql(),
    )
    .await;
    // The recording's unreadable memory: a created_at of 'infinity' no timestamp holds.
    execute(
        &db,
        format!(
            "INSERT INTO memories (id, project_id, is_global, memory_type, content, source_type,
                                   tags, rationale, created_at, updated_at)
                VALUES ('{memory}', '{project}', false, 'fact',
                        'Synthetic closed corpus task. Synthetic corpus change summary.', 'user',
                        '[]'::jsonb, 'Recorded by the memory corpus.', 'infinity',
                        '2026-01-01 00:00:00+00');"
        ),
    )
    .await;
    let family = started(&db).await;

    let reply = review(
        &family,
        &caller(&project, &session),
        "#1",
        SUMMARY,
        &session,
    )
    .await;
    // Python's code and message prefix; the tail is fixed where Python appends the store's text.
    assert_eq!(
        reply.as_ref().map(|reply| &reply["error"]),
        Some(&recording["response"]["error"])
    );
    assert_eq!(
        reply,
        Some(json!({
            "success": false,
            "error": "memory_search_failed",
            "message": "Memory search failed for task #1: Internal server error"
        }))
    );
}

/// One session's stored review queue and review records, as JSON text.
async fn review_state(db: &gobby_test_support::database::RunDatabase, session: &str) -> String {
    let (url, session) = (db.url().to_owned(), session.to_owned());
    tokio::task::spawn_blocking(move || {
        let mut connection =
            connect_readwrite_without_grant(&url).expect("open private test database");
        connection
            .query_one(
                "SELECT jsonb_build_object(
                     'pending', variables->'_memory_pending_task_reviews',
                     'records', COALESCE(variables->'_memory_task_review_records', '[]'::jsonb),
                     'delivered', variables->'_memory_review_stop_delivered'
                 )::text
                 FROM session_variables WHERE session_id = $1::text::uuid",
                &[&session],
            )
            .expect("review state")
            .get::<_, String>(0)
    })
    .await
    .expect("read review state")
}

/// Regression witness: the closure is matched exactly, so a session queued on the same task
/// under another `closed_at` keeps its entry and gets no record, while one queued on this
/// closure is acknowledged.
#[tokio::test]
async fn review_task_memories_releases_only_the_exact_closure() {
    let db = database(true).await;
    identities(&db).await;
    let (project, reviewer, task) = (uuid(0x171), uuid(0x271), uuid(0x371));
    let (same, earlier) = (uuid(0x272), uuid(0x273));
    let closure = format!("{task}:{CLOSED_AT}");
    let stale = format!("{task}:2026-01-01T00:01:00+00:00");
    execute(
        &db,
        Case {
            project: &project,
            sessions: &[(&reviewer, None), (&same, None), (&earlier, None)],
            task: &task,
            title: "Exact closure",
            closed_by: Some(&reviewer),
        }
        .sql(),
    )
    .await;
    execute(
        &db,
        format!(
            "INSERT INTO session_variables (session_id, variables) VALUES
                ('{same}', jsonb_build_object('_memory_pending_task_reviews', jsonb_build_array(
                    jsonb_build_object('closure_id', '{closure}', 'task_id', '{task}',
                                       'task_ref', '#1')))),
                ('{earlier}', jsonb_build_object('_memory_pending_task_reviews', jsonb_build_array(
                    jsonb_build_object('closure_id', '{stale}', 'task_id', '{task}',
                                       'task_ref', '#1'))));"
        ),
    )
    .await;
    let family = started(&db).await;

    let reply = review(
        &family,
        &caller(&project, &reviewer),
        "#1",
        SUMMARY,
        &reviewer,
    )
    .await;
    assert_eq!(
        reply.as_ref().map(|reply| &reply["success"]),
        Some(&json!(true))
    );
    let same_state: Value = serde_json::from_str(&review_state(&db, &same).await).expect("json");
    assert_eq!(
        same_state["records"]
            .as_array()
            .map(|records| records.iter().map(|r| r["closure_id"].clone()).collect()),
        Some(vec![json!(closure)])
    );
    // Its queue is fully reviewed, which releases its post-close gate.
    assert_eq!(same_state["delivered"], json!(true));
    let earlier_state: Value =
        serde_json::from_str(&review_state(&db, &earlier).await).expect("json");
    assert_eq!(
        earlier_state,
        json!({
            "pending": [{"closure_id": stale, "task_id": task, "task_ref": "#1"}],
            "records": [],
            "delivered": null
        })
    );
}

/// Regression witness: search reaches the caller's project and global memories only. A
/// matching memory of another project is no candidate; the same text in the project, or
/// global from elsewhere, is.
#[tokio::test]
async fn review_task_memories_searches_the_project_and_global_memories_only() {
    let db = database(true).await;
    identities(&db).await;
    let (project, elsewhere) = (uuid(0x181), uuid(0x182));
    let (session, task) = (uuid(0x281), uuid(0x381));
    let [own, shared, foreign] = [0x481, 0x482, 0x483].map(uuid);
    execute(
        &db,
        Case {
            project: &project,
            sessions: &[(&session, None)],
            task: &task,
            title: "Osprey tally",
            closed_by: Some(&session),
        }
        .sql(),
    )
    .await;
    execute(
        &db,
        format!(
            "INSERT INTO projects (id, name) VALUES ('{elsewhere}', 'review elsewhere');
             INSERT INTO memories (id, project_id, is_global, memory_type, content, tags) VALUES
                ('{own}', '{project}', false, 'fact', 'Osprey tally recount.', '[]'::jsonb),
                ('{shared}', '{elsewhere}', true, 'fact', 'Osprey tally method.', '[]'::jsonb),
                ('{foreign}', '{elsewhere}', false, 'fact', 'Osprey tally notes.', '[]'::jsonb);"
        ),
    )
    .await;
    let family = started(&db).await;

    let reply = review(
        &family,
        &caller(&project, &session),
        "#1",
        "Osprey tally recount.",
        &session,
    )
    .await;
    let mut found: Vec<String> = candidates(reply.as_ref())
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    found.sort();
    assert_eq!(found, vec![own, shared]);
}
