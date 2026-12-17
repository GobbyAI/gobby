//! `delegate_task` in the dormant claim candidate (RED, #26592).
//!
//! Python's two recorded calls replay through the recorded fixture of `update.rs`. The other
//! cases follow `mcp_proxy/tools/tasks/_session.py:38-66` and `storage/tasks/_delegation.py`:
//! the task resolves first, then the receiving session in the task's project, then the stored
//! checks run in Python's order (a blank reason, self-delegation, the task under its row lock,
//! the filer or the current receiver after the filer ended, an open unclaimed task, a live
//! receiver, the receiver in the task's project). Every refusal answers `{"error": <text>}` and
//! writes nothing. The HTTP delegate route stays on Python (`write_claims.rs`).

use super::update::seed_recorded;
use super::*;

macro_rules! delegate_json {
    ($name:literal) => {
        include_str!(concat!("../../../../tests/contracts/v3/", $name, ".json"))
    };
}

/// The project of the synthetic delegation fixture, and another project.
const DELEGATE_PROJECT: &str = "d5200000-0000-4000-8000-000000000001";
const DELEGATE_ELSEWHERE: &str = "d5200000-0000-4000-8000-000000000002";
/// Sessions of [`DELEGATE_PROJECT`]: the filer (`#1`), the receiver (`#2`), a bystander (`#3`),
/// an expired session (`#4`) and a completed one (`#5`).
const FILER: &str = "d5200000-0000-4000-8000-000000000011";
const RECEIVER: &str = "d5200000-0000-4000-8000-000000000012";
const BYSTANDER: &str = "d5200000-0000-4000-8000-000000000013";
const EXPIRED: &str = "d5200000-0000-4000-8000-000000000014";
const COMPLETED: &str = "d5200000-0000-4000-8000-000000000015";
/// A live session of [`DELEGATE_ELSEWHERE`].
const OUTSIDER: &str = "d5200000-0000-4000-8000-000000000016";
/// Tasks of [`DELEGATE_PROJECT`], all filed by [`FILER`]: open (`#1`), closed (`#2`), claimed by
/// the bystander (`#3`), and open and delegated to the receiver (`#4`).
const OPEN_TASK: &str = "d5200000-0000-4000-8000-000000000021";
const CLOSED_TASK: &str = "d5200000-0000-4000-8000-000000000022";
const CLAIMED_TASK: &str = "d5200000-0000-4000-8000-000000000023";
const DELEGATED_TASK: &str = "d5200000-0000-4000-8000-000000000024";
/// The seeded timestamp of every fixture task.
const SEEDED_AT: &str = "2026-01-01 00:00:00+00";
/// A fixture task: id, seq_num, closed, claimant, receiver.
type TaskRow = (
    &'static str,
    i32,
    bool,
    Option<&'static str>,
    Option<&'static str>,
);

const NO_SESSION: &str = "No session context available. Ensure session_id is set.";
const REASON_REQUIRED: &str = "Delegation reason is required";
const SELF: &str = "Cannot delegate a task to self";
const NOT_AUTHORIZED: &str = "Only the session that filed the task or its current receiver \
                              after the filer ended may delegate it";
const NOT_OPEN: &str = "Only an open, unclaimed task may be delegated";
const NOT_LIVE: &str = "Delegation requires a live receiving session";
const OTHER_PROJECT: &str = "The receiving session must belong to the task project";

/// `resolve_session_reference`'s text for an unknown `#N` (`storage/session_resolution.py`).
fn missing_session(seq: u32) -> String {
    format!(
        "Session #{seq} not found in project. #N refs are project-scoped; address a session in \
         another project as '<project>#N' (project name or UUID) or by its full session UUID."
    )
}

fn claim_registry(url: &str) -> Result<ToolRegistry> {
    Ok(registry(gobby_tasks::mcp::claim_candidate_fragments(
        pool(url)?,
        MACHINE.parse()?,
        None,
        None,
        None,
    ))?)
}

/// Call `delegate_task` and answer as the REST transport does; an error the registry raises,
/// an unknown tool included, answers `{"raised": <its text>}` so an assertion reports it.
async fn delegate(registry: &ToolRegistry, context: ToolContext, arguments: Value) -> Value {
    match registry
        .call(TASKS, "delegate_task", context, arguments)
        .await
    {
        Ok(output) => rest_payload(output),
        Err(error) => json!({"raised": error.to_string()}),
    }
}

fn as_session(session: &str) -> ToolContext {
    session_context(session, DELEGATE_PROJECT)
}

fn refused(error: &str) -> Value {
    json!({"error": error, "success": false})
}

fn arguments(task: &str, to: &str, reason: &str) -> Value {
    json!({"task_id": task, "delegated_to_session_ref": to, "reason": reason})
}

/// Every stored task's id, delegation columns and `updated_at`, by id.
async fn delegations(client: &Client) -> Result<Vec<Vec<Option<String>>>> {
    Ok(client
        .query(
            "SELECT id::text, delegated_to_session_id::text, delegated_by_session_id::text,
                    delegation_reason, delegated_at::text, updated_at::text
             FROM tasks ORDER BY id",
            &[],
        )
        .await?
        .iter()
        .map(|row| {
            (0..6)
                .map(|column| row.get::<_, Option<String>>(column))
                .collect()
        })
        .collect())
}

async fn session_by_external_id(client: &Client, external: &str) -> Result<String> {
    Ok(client
        .query_one(
            "SELECT id::text FROM sessions WHERE external_id = $1",
            &[&external],
        )
        .await?
        .get(0))
}

/// `delegated_at` is Python's `datetime.isoformat()` of an aware UTC timestamp, and equals the
/// stored `delegated_at` of `task`.
async fn assert_stored_delegated_at(client: &Client, task: &str, answered: &Value) -> Result<()> {
    let text = answered.as_str().expect("delegated_at is a string");
    assert!(
        text.contains('T') && text.ends_with("+00:00"),
        "delegated_at {text} is no isoformat of a UTC timestamp"
    );
    let equal: bool = client
        .query_one(
            "SELECT delegated_at = $2::text::timestamptz FROM tasks WHERE id = $1::text::uuid",
            &[&task, &text],
        )
        .await?
        .get(0);
    assert!(equal, "delegated_at {text} is not the stored one");
    Ok(())
}

async fn insert_delegate_session(
    client: &Client,
    (id, project, seq, status): (&str, &str, i32, &str),
) -> Result<()> {
    client
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)
             VALUES ($1::text::uuid, $1, $2::text::uuid, 'codex', $3::text::uuid, $4, $5)",
            &[&id, &MACHINE, &project, &status, &seq],
        )
        .await?;
    Ok(())
}

/// The synthetic delegation fixture: both projects, their sessions and the four tasks.
async fn seed_delegation(client: &Client) -> Result<()> {
    seed_machine(client).await?;
    for (id, name) in [
        (DELEGATE_PROJECT, "delegation"),
        (DELEGATE_ELSEWHERE, "delegation elsewhere"),
    ] {
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
                &[&id, &name],
            )
            .await?;
    }
    for session in [
        (FILER, DELEGATE_PROJECT, 1, "active"),
        (RECEIVER, DELEGATE_PROJECT, 2, "active"),
        (BYSTANDER, DELEGATE_PROJECT, 3, "active"),
        (EXPIRED, DELEGATE_PROJECT, 4, "expired"),
        (COMPLETED, DELEGATE_PROJECT, 5, "completed"),
        (OUTSIDER, DELEGATE_ELSEWHERE, 1, "active"),
    ] {
        insert_delegate_session(client, session).await?;
    }
    let tasks: [TaskRow; 4] = [
        (OPEN_TASK, 1, false, None, None),
        (CLOSED_TASK, 2, true, None, None),
        (CLAIMED_TASK, 3, false, Some(BYSTANDER), None),
        (DELEGATED_TASK, 4, false, None, Some(RECEIVER)),
    ];
    for (id, seq, closed, claimed, delegated) in tasks {
        client
            .execute(
                "INSERT INTO tasks (id, project_id, title, seq_num, created_in_session_id,
                                    claimed_by_session_id, delegated_to_session_id,
                                    delegated_by_session_id, delegation_reason, delegated_at,
                                    closed_at, closed_reason, created_at, updated_at)
                 VALUES ($1::text::uuid, $2::text::uuid, 'delegation fixture', $3,
                         $4::text::uuid, $5::text::uuid, $6::text::uuid,
                         CASE WHEN $6::text IS NULL THEN NULL ELSE $4::text::uuid END,
                         CASE WHEN $6::text IS NULL THEN NULL ELSE 'seeded' END,
                         CASE WHEN $6::text IS NULL THEN NULL ELSE $8::text::timestamptz END,
                         CASE WHEN $7 THEN $8::text::timestamptz END,
                         CASE WHEN $7 THEN 'done' END,
                         $8::text::timestamptz, $8::text::timestamptz)",
                &[
                    &id,
                    &DELEGATE_PROJECT,
                    &seq,
                    &FILER,
                    &claimed,
                    &delegated,
                    &closed,
                    &SEEDED_AT,
                ],
            )
            .await?;
    }
    Ok(())
}

#[test]
fn delegate_descriptor_matches_python_listing() -> Result<()> {
    let registry = claim_registry("postgresql://test@127.0.0.1:1/test")?;
    let schema = structured(delegate_json!("tasks_mcp_schema_delegate_task"))["tool"].clone();
    let listed = recorded_listing(TASKS)
        .into_iter()
        .find(|entry| entry["name"] == "delegate_task")
        .expect("delegate_task in the recorded listing");
    let registered = registry.tool(TASKS, "delegate_task");
    assert!(
        registered.is_some(),
        "delegate_task is not in the claim candidate"
    );
    let Some(registered) = registered else {
        return Ok(());
    };
    assert_eq!(registered.description(), schema["description"]);
    assert_eq!(registered.input_schema(), &schema["inputSchema"]);
    assert_eq!(
        registered.brief().map(Value::from),
        Some(listed["brief"].clone())
    );
    assert!(!registered.read_only());
    Ok(())
}

/// Python's recorded success: the filer delegates `#1` to the receiver `#2`. The recording
/// normalises the two session ids by first appearance and the timestamp by rank, so the test
/// puts the seeded ids and the stored timestamp in their places.
#[test]
fn delegate_task_replays_pythons_recorded_delegation() -> Result<()> {
    with_database_url(async |url, client| {
        let case = Case {
            name: "tasks_mcp_delegate_task_ok",
            project: "429a68f5-7ca5-57a3-ad3d-f42679ba8a5b",
            json: delegate_json!("tasks_mcp_delegate_task_ok"),
            sql: include_str!(
                "../../../../tests/contracts/v3/seeds/tasks_mcp_delegate_task_ok.sql"
            ),
        };
        let (context, _checkout) = seed_recorded(&client, &case, None).await?;
        let recording = parsed(case.json);
        let filer = session_by_external_id(&client, "tasks_mcp_delegate_task_ok/filer").await?;
        let receiver =
            session_by_external_id(&client, "tasks_mcp_delegate_task_ok/receiver").await?;
        let answer = delegate(
            &claim_registry(&url)?,
            context,
            recording["invocation"]["arguments"].clone(),
        )
        .await;
        let task = recording["response"]["result"]["task_id"]
            .as_str()
            .expect("recorded task id");
        let mut expected = recording["response"].clone();
        expected["result"]["delegated_to_session_id"] = json!(receiver);
        expected["result"]["delegated_by_session_id"] = json!(filer);
        if let Some(at) = answer["result"].get("delegated_at") {
            assert_stored_delegated_at(&client, task, at).await?;
            expected["result"]["delegated_at"] = at.clone();
        }
        assert_eq!(answer, expected);
        assert_eq!(answer.to_string(), expected.to_string());
        let stored = client
            .query_one(
                "SELECT delegated_to_session_id::text, delegated_by_session_id::text,
                        delegation_reason, updated_at > created_at
                 FROM tasks WHERE id = $1::text::uuid",
                &[&task],
            )
            .await?;
        assert_eq!(stored.get::<_, Option<String>>(0), Some(receiver));
        assert_eq!(stored.get::<_, Option<String>>(1), Some(filer));
        assert_eq!(
            stored.get::<_, Option<String>>(2).as_deref(),
            Some("Synthetic hand-over to the receiver")
        );
        assert!(stored.get::<_, bool>(3), "updated_at moves");
        Ok(())
    })
}

/// Python's recorded refusal of an unknown task reference; nothing is written.
#[test]
fn delegate_task_replays_pythons_recorded_missing_task() -> Result<()> {
    with_database_url(async |url, client| {
        let case = Case {
            name: "tasks_mcp_delegate_task_not_found",
            project: "228cb963-fa09-555b-a04c-545b4fc20748",
            json: delegate_json!("tasks_mcp_delegate_task_not_found"),
            sql: "",
        };
        let (context, _checkout) = seed_recorded(&client, &case, None).await?;
        let recording = parsed(case.json);
        let before = delegations(&client).await?;
        let answer = delegate(
            &claim_registry(&url)?,
            context,
            recording["invocation"]["arguments"].clone(),
        )
        .await;
        assert_eq!(answer, recording["response"]);
        assert_eq!(answer.to_string(), recording["response"].to_string());
        assert_eq!(delegations(&client).await?, before);
        Ok(())
    })
}

/// The filer delegates by `#N` and by session UUID; the reason is stored stripped, the answer
/// echoes the reference as given and carries Python's six fields in its order, and only the
/// delegated task changes.
#[test]
fn the_filer_delegates_an_open_task_by_seq_and_by_uuid() -> Result<()> {
    for (to, receiver) in [("#2", RECEIVER), (RECEIVER, RECEIVER), ("#3", BYSTANDER)] {
        with_database_url(async |url, client| {
            seed_delegation(&client).await?;
            let before = delegations(&client).await?;
            let answer = delegate(
                &claim_registry(&url)?,
                as_session(FILER),
                arguments("#1", to, "  hand over  "),
            )
            .await;
            let at = answer["result"]["delegated_at"].clone();
            let expected = json!({
                "success": true,
                "result": {
                    "task_id": OPEN_TASK,
                    "delegated_to_session_ref": to,
                    "delegated_to_session_id": receiver,
                    "delegated_by_session_id": FILER,
                    "reason": "hand over",
                    "delegated_at": at,
                },
            });
            assert_eq!(answer, expected, "{to}");
            assert_eq!(answer.to_string(), expected.to_string(), "{to}");
            assert_stored_delegated_at(&client, OPEN_TASK, &at).await?;
            let after = delegations(&client).await?;
            assert_eq!(after.len(), before.len(), "{to}");
            for (old, new) in before.iter().zip(&after) {
                if old[0].as_deref() == Some(OPEN_TASK) {
                    assert_eq!(new[1].as_deref(), Some(receiver), "{to}");
                    assert_eq!(new[2].as_deref(), Some(FILER), "{to}");
                    assert_eq!(new[3].as_deref(), Some("hand over"), "{to}");
                    assert_ne!(new[5], old[5], "{to}: updated_at moves");
                } else {
                    assert_eq!(new, old, "{to}: only the delegated task changes");
                }
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// The current receiver may delegate on once the filer has ended: expired or closed, not
/// merely completed (`TERMINAL_SESSION_STATUSES` plus `closed`). While the filer is live, or
/// after it only completed, the receiver is refused and nothing is written.
#[test]
fn the_receiver_delegates_on_only_after_the_filer_ended() -> Result<()> {
    for (filer_status, admitted) in [
        ("expired", true),
        ("closed", true),
        ("active", false),
        ("completed", false),
    ] {
        with_database_url(async |url, client| {
            seed_delegation(&client).await?;
            client
                .execute(
                    "UPDATE sessions SET status = $2 WHERE id = $1::text::uuid",
                    &[&FILER, &filer_status],
                )
                .await?;
            let before = delegations(&client).await?;
            let answer = delegate(
                &claim_registry(&url)?,
                as_session(RECEIVER),
                arguments("#4", "#3", "passing it on"),
            )
            .await;
            if admitted {
                let at = answer["result"]["delegated_at"].clone();
                let expected = json!({
                    "success": true,
                    "result": {
                        "task_id": DELEGATED_TASK,
                        "delegated_to_session_ref": "#3",
                        "delegated_to_session_id": BYSTANDER,
                        "delegated_by_session_id": RECEIVER,
                        "reason": "passing it on",
                        "delegated_at": at,
                    },
                });
                assert_eq!(answer, expected, "filer {filer_status}");
                assert_stored_delegated_at(&client, DELEGATED_TASK, &at).await?;
            } else {
                assert_eq!(answer, refused(NOT_AUTHORIZED), "filer {filer_status}");
                assert_eq!(delegations(&client).await?, before, "filer {filer_status}");
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// Each refusal answers Python's text and writes nothing. Where two refusals apply, the one
/// Python checks first answers: the task, then the receiving session reference, then the
/// reason, self-delegation, authority, an open unclaimed task, a live receiver and the
/// receiver's project.
#[test]
fn delegate_task_refuses_in_pythons_order_and_writes_nothing() -> Result<()> {
    let missing_session_77 = missing_session(77);
    let cases: Vec<(&str, ToolContext, Value, Value)> = vec![
        (
            "no session",
            ToolContext {
                project_id: Some(DELEGATE_PROJECT.to_owned()),
                machine_id: Some(MACHINE.to_owned()),
                ..Default::default()
            },
            arguments("#1", "#2", "why"),
            refused(NO_SESSION),
        ),
        (
            "a missing task before a missing session",
            as_session(FILER),
            arguments("#99", "#77", " "),
            refused("Task #99 not found in project"),
        ),
        (
            "a missing session before a blank reason",
            as_session(FILER),
            arguments("#1", "#77", "   "),
            refused(&missing_session_77),
        ),
        (
            "a blank reason before self-delegation",
            as_session(FILER),
            arguments("#1", "#1", " \t "),
            refused(REASON_REQUIRED),
        ),
        (
            "a reason of only Python's extra separators",
            as_session(FILER),
            arguments("#1", "#2", "\u{1c}\u{1d}\u{1e}\u{1f}"),
            refused(REASON_REQUIRED),
        ),
        (
            "self-delegation before the task state",
            as_session(FILER),
            arguments("#2", FILER, "mine"),
            refused(SELF),
        ),
        (
            "the claimant who did not file it",
            as_session(BYSTANDER),
            arguments("#3", "#2", "not mine"),
            refused(NOT_AUTHORIZED),
        ),
        (
            "a closed task before an expired receiver",
            as_session(FILER),
            arguments("#2", "#4", "closed"),
            refused(NOT_OPEN),
        ),
        (
            "a claimed task",
            as_session(FILER),
            arguments("#3", "#2", "claimed"),
            refused(NOT_OPEN),
        ),
        (
            "an expired receiver",
            as_session(FILER),
            arguments("#1", EXPIRED, "ended"),
            refused(NOT_LIVE),
        ),
        (
            "a completed receiver",
            as_session(FILER),
            arguments("#1", "#5", "completed"),
            refused(NOT_LIVE),
        ),
        (
            "a receiver of another project",
            as_session(FILER),
            arguments("#1", OUTSIDER, "elsewhere"),
            refused(OTHER_PROJECT),
        ),
    ];
    with_database_url(async |url, client| {
        seed_delegation(&client).await?;
        let registry = claim_registry(&url)?;
        let before = delegations(&client).await?;
        for (name, context, args, expected) in cases {
            let answer = delegate(&registry, context, args).await;
            assert_eq!(answer, expected, "{name}");
            assert_eq!(answer.to_string(), expected.to_string(), "{name}");
            assert_eq!(delegations(&client).await?, before, "{name}");
        }
        Ok(())
    })
}

/// The receiver delegates on after the filer ended only while its own session is live and in
/// the task's project, as its session row reads inside the delegation's transaction; otherwise
/// it is refused and nothing is written. Python reads the same row; it checks the filer's own
/// session for neither.
#[test]
fn the_receiver_must_itself_be_live_and_in_the_task_project() -> Result<()> {
    for (change, value) in [
        (
            "UPDATE sessions SET status = $2 WHERE id = $1::text::uuid",
            "expired",
        ),
        (
            "UPDATE sessions SET project_id = $2::text::uuid WHERE id = $1::text::uuid",
            DELEGATE_ELSEWHERE,
        ),
    ] {
        with_database_url(async |url, client| {
            seed_delegation(&client).await?;
            client
                .execute(
                    "UPDATE sessions SET status = 'expired' WHERE id = $1::text::uuid",
                    &[&FILER],
                )
                .await?;
            client.execute(change, &[&RECEIVER, &value]).await?;
            let before = delegations(&client).await?;
            let answer = delegate(
                &claim_registry(&url)?,
                as_session(RECEIVER),
                arguments("#4", "#3", "passing it on"),
            )
            .await;
            assert_eq!(answer, refused(NOT_AUTHORIZED), "{value}");
            assert_eq!(delegations(&client).await?, before, "{value}");
            Ok(())
        })?;
    }
    Ok(())
}

/// A delegation waiting on the task's row lock checks the task and both sessions as committed
/// when it acquires the lock: a claim or a receiver that ended while it waited refuses it, and
/// nothing is written.
#[test]
fn a_delegation_checks_what_committed_while_it_waited_for_the_task() -> Result<()> {
    // test-quality: allow SLEEP_IN_TEST -- bounded poll for the delegation to wait on a PostgreSQL row lock
    for (change, subject, expected) in [
        (
            "UPDATE tasks SET claimed_by_session_id = $2::text::uuid WHERE id = $1::text::uuid",
            (OPEN_TASK, BYSTANDER),
            NOT_OPEN,
        ),
        (
            "UPDATE sessions SET status = $2 WHERE id = $1::text::uuid",
            (RECEIVER, "expired"),
            NOT_LIVE,
        ),
    ] {
        with_database_url(async |url, mut client| {
            seed_delegation(&client).await?;
            let registry = claim_registry(&url)?;
            let before = delegations(&client).await?;
            let gate = client.transaction().await?;
            gate.execute(
                "SELECT 1 FROM tasks WHERE id = $1::text::uuid FOR UPDATE",
                &[&OPEN_TASK],
            )
            .await?;
            let release = async move {
                let mut waiting: i64 = 0;
                for _ in 0..100 {
                    gate.batch_execute("SELECT pg_stat_clear_snapshot()")
                        .await?;
                    waiting = gate
                        .query_one(
                            "SELECT count(*) FROM pg_stat_activity
                             WHERE datname = current_database()
                               AND application_name = 'gobby-gdaemon-gtasks-mcp-test'
                               AND wait_event_type = 'Lock'",
                            &[],
                        )
                        .await?
                        .get(0);
                    if waiting == 1 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                gate.execute(change, &[&subject.0, &subject.1]).await?;
                gate.commit().await?;
                anyhow::Ok(waiting)
            };
            let (waiting, answer) = tokio::time::timeout(Duration::from_secs(20), async {
                tokio::join!(
                    release,
                    delegate(&registry, as_session(FILER), arguments("#1", "#2", "race")),
                )
            })
            .await?;
            assert_eq!(waiting?, 1, "{expected}");
            assert_eq!(answer, refused(expected), "{expected}");
            assert_eq!(delegations(&client).await?, before, "{expected}");
            Ok(())
        })?;
    }
    Ok(())
}
