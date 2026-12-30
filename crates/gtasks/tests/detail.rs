//! Parity tests for task detail, session links, files, checkout scope, diff paging and
//! suggestions. Recorded cases replay `tests/contracts/v3` seeds and assert the recorded
//! Python result. Diff expectations come from the Python pager run against the same
//! fixture repository.
//!
//! Per OS: the Git fixtures use POSIX paths, symlinks and a shell wrapper, so the Git
//! tests run on macOS and Linux. The Windows drive, UNC and junction legs are unproven
//! here and are recorded for post-port smoke.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::Result;
use gobby_core::daemon_git::DaemonGit;
use gobby_core::mcp::{ToolCaller, ToolContext, ToolError, ToolRegistry};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_tasks::detail::{
    get_session_tasks, get_task, get_task_sessions, get_worked_on_task,
    read_task_durable_stop_wait, task_comments,
};
#[cfg(unix)]
use gobby_tasks::diff::get_task_diff;
use gobby_tasks::diff::{DiffRequest, task_diff_page};
use gobby_tasks::files::{find_file_overlaps, get_affected_files, get_artifacts};
#[cfg(unix)]
use gobby_tasks::git::{CheckoutScope, RepoPathRefusal, resolve_task_repo_path};
use gobby_tasks::mcp::{TASKS_SERVER, compose, observed_files_candidate_fragments};
use gobby_tasks::suggest::{SuggestOptions, suggest_next_task};
use serde_json::{Value, json};
use tokio_postgres::Client;
use uuid::Uuid;

mod support;
use support::{
    BLOCKED, BLOCKER, CHILD, FOREIGN, FOREIGN_PROJECT, PROJECT, ROOT, add_edge, with_database,
    with_database_url,
};

const MACHINE: &str = "30000000-0000-0000-0000-000000000001";
const OTHER_MACHINE: &str = "30000000-0000-0000-0000-000000000002";
const SESSION: &str = "40000000-0000-0000-0000-000000000001";
const OTHER_MACHINE_SESSION: &str = "40000000-0000-0000-0000-000000000002";
const UNSTORED_SESSION: &str = "40000000-0000-0000-0000-000000000003";

#[test]
fn durable_stop_wait_reads_only_objective_evidence_for_a_unique_project_task() -> Result<()> {
    with_database(async |client| {
        let project = Uuid::parse_str(PROJECT)?;
        let mut outcomes = Vec::new();
        for reference in [BLOCKED, "#3", "3", ROOT, "#1", FOREIGN, "#999", "malformed"] {
            outcomes.push(read_task_durable_stop_wait(&client, reference, project).await?);
        }

        add_edge(&client, ROOT, CHILD).await?;
        client
            .execute(
                "UPDATE tasks SET blocked_by_merge = TRUE WHERE id = $1::text::uuid",
                &[&ROOT],
            )
            .await?;
        outcomes.push(read_task_durable_stop_wait(&client, ROOT, project).await?);

        client
            .execute(
                "UPDATE tasks SET closed_at = now(), closed_reason = 'fixture closure'
                 WHERE id = $1::text::uuid",
                &[&BLOCKER],
            )
            .await?;
        outcomes.push(read_task_durable_stop_wait(&client, BLOCKED, project).await?);

        for (flag, timestamp, reason) in [
            (false, false, "reason alone"),
            (true, false, "\t\u{a0}\u{1c} "),
            (false, true, " awaiting review "),
            (true, false, " awaiting review "),
        ] {
            client
                .execute(
                    "UPDATE tasks
                     SET is_escalated = $2, escalated_at = CASE WHEN $3 THEN now() END,
                         escalation_reason = $4
                     WHERE id = $1::text::uuid",
                    &[&CHILD, &flag, &timestamp, &reason],
                )
                .await?;
            outcomes.push(read_task_durable_stop_wait(&client, CHILD, project).await?);
        }

        assert_eq!(
            outcomes,
            [
                Some(true),
                Some(true),
                Some(true),
                Some(false),
                None,
                None,
                None,
                None,
                Some(false),
                Some(false),
                Some(false),
                Some(false),
                Some(true),
                Some(true),
            ]
        );
        Ok(())
    })
}

macro_rules! case {
    ($name:literal) => {
        (
            $name,
            include_str!(concat!("../../../tests/contracts/v3/", $name, ".json")),
            include_str!(concat!("../../../tests/contracts/v3/seeds/", $name, ".sql")),
        )
    };
}

/// The recorded Python response of a contract case.
fn recorded(json: &str) -> Value {
    serde_json::from_str::<Value>(json).expect("recorded case")["response"].clone()
}

/// Seed the case project and replay its recorded seed SQL.
async fn replay(client: &Client, (name, _, sql): (&str, &str, &str), project: &str) -> Result<()> {
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
            &[&project, &name],
        )
        .await?;
    let reader = format!("(SELECT machine_id FROM sessions WHERE external_id = '{name}/reader')");
    client
        .batch_execute(&sql.replace(&reader, &format!("'{MACHINE}'")))
        .await?;
    Ok(())
}

async fn seed_machines(client: &Client) -> Result<()> {
    client
        .batch_execute(&format!(
            "WITH owner AS (
                INSERT INTO users (id, email, name, password_hash)
                VALUES (gen_random_uuid(), 'gtasks-detail@example.invalid', 'gtasks detail', 'unused')
                RETURNING id
             )
             INSERT INTO machines (id, hostname, owner_user_id)
             SELECT m.id, m.hostname, owner.id FROM owner,
                (VALUES ('{MACHINE}'::uuid, 'current'), ('{OTHER_MACHINE}'::uuid, 'other'))
                    AS m(id, hostname);
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num,
                had_edits, message_count, turn_count, tool_call_count)
             VALUES ('{SESSION}', 'detail-claimer', '{MACHINE}', 'claude', '{PROJECT}', 'active', 1,
                FALSE, 0, 0, 0);"
        ))
        .await?;
    Ok(())
}

/// The Python `task_state_payload` of an open, unclaimed, unblocked task.
fn open_state() -> Value {
    json!({
        "is_closed": false, "closed_at": null, "is_claimed": false,
        "claimed_by_session_id": null, "is_blocked": false, "is_escalated": false
    })
}

#[test]
fn task_detail_matches_python() -> Result<()> {
    with_database(async |client| {
        let get_ok = case!("tasks_mcp_get_task_ok");
        replay(&client, get_ok, "33cc44b3-da14-5cc0-ba5e-658f8fdf132d").await?;
        assert_eq!(
            get_task(&client, "#1", "33cc44b3-da14-5cc0-ba5e-658f8fdf132d", true).await?,
            recorded(get_ok.1)["result"],
        );
        // The REST wrapper adds "success"; the tool payload carries only error and found.
        let mut not_found = recorded(include_str!(
            "../../../tests/contracts/v3/tasks_mcp_get_task_not_found.json"
        ));
        not_found.as_object_mut().map(|map| map.remove("success"));
        assert_eq!(get_task(&client, "#9090", PROJECT, true).await?, not_found);

        // Reference errors keep each TaskNotFoundError text (storage/tasks/_id.py:57-104,
        // mcp_proxy/tools/tasks/_resolution.py:40-55). An unknown UUID fails in storage
        // `get_task` first (storage/tasks/_read.py:43-46), so the resolver's
        // "Task with UUID" branch never answers.
        let unknown = "20000000-0000-0000-0000-0000000000ff";
        for (reference, error) in [
            ("9090", "Task #9090 not found in project".to_owned()),
            (
                "9.9",
                "Task with path '9.9' not found in project".to_owned(),
            ),
            ("#0", "Invalid seq_num: #0 (must be positive)".to_owned()),
            ("#x", "Invalid seq_num format: #x".to_owned()),
            (unknown, format!("Task {unknown} not found")),
        ] {
            assert_eq!(
                get_task(&client, reference, PROJECT, true).await?,
                json!({"error": error, "found": false}),
                "{reference}"
            );
        }
        // `str.isdigit` and `int()` read every script's digits, and `int()` refuses a digit that
        // is not decimal or a number past 4300 digits. The tool hands a bare number on as `#N`.
        for reference in [
            "#\u{663}",
            "\u{663}",
            "\u{660}\u{663}",
            "# +\u{660}_\u{663} ",
        ] {
            assert_eq!(
                get_task(&client, reference, PROJECT, true).await?["id"],
                BLOCKED,
                "{reference}"
            );
        }
        let long = "1".repeat(4301);
        for (reference, error) in [
            (
                "\u{664}\u{662}",
                "Task #\u{664}\u{662} not found in project".to_owned(),
            ),
            (
                "#\u{660}",
                "Invalid seq_num: #\u{660} (must be positive)".to_owned(),
            ),
            (
                "#-\u{663}",
                "Invalid seq_num: #-\u{663} (must be positive)".to_owned(),
            ),
            ("\u{b2}", "Invalid seq_num format: #\u{b2}".to_owned()),
            ("#3\u{b2}", "Invalid seq_num format: #3\u{b2}".to_owned()),
            (long.as_str(), format!("Invalid seq_num format: #{long}")),
            (
                "\u{661}.\u{b2}",
                "Task with path '\u{661}.\u{b2}' not found in project".to_owned(),
            ),
        ] {
            assert_eq!(
                get_task(&client, reference, PROJECT, true).await?,
                json!({"error": error, "found": false}),
                "{reference}"
            );
        }
        // A UUID resolves without project scope for callers outside confinement (H1).
        assert_eq!(
            get_task(&client, FOREIGN, PROJECT, true).await?["id"],
            FOREIGN
        );

        // Brief card dependency summaries (_formatters.py:123-142,174-205).
        let card = get_task(&client, "#3", PROJECT, true).await?;
        assert_eq!(card["id"], BLOCKED);
        assert_eq!(
            card["dependencies"]["blocked_by"],
            json!([{
                "ref": "#5", "id": BLOCKER, "title": "waiting prerequisite",
                "state": open_state(), "dep_type": "blocks"
            }]),
        );
        assert_eq!(card["dependencies"]["blocking"], json!([]));
        assert_eq!(card["attestations"], json!([]));
        let blocking = &get_task(&client, "#5", PROJECT, true).await?["dependencies"]["blocking"];
        assert_eq!(blocking.as_array().map(Vec::len), Some(1), "{blocking}");
        for (key, value) in [
            ("ref", json!("#3")),
            ("id", json!(BLOCKED)),
            ("dep_type", json!("blocks")),
        ] {
            assert_eq!(blocking[0][key], value, "{key}");
        }
        assert_eq!(blocking[0]["title"], "blocked root");

        // Full record: Task.to_dict plus dependency rows, candidate time, receipts and
        // attestations (_crud.py:455-470, storage/tasks/_models.py:364-410).
        let full = get_task(&client, "#3", PROJECT, false).await?;
        let keys: Vec<&str> = full
            .as_object()
            .map(|map| map.keys().map(String::as_str).collect())
            .unwrap_or_default();
        let expected = vec![
            "ref",
            "project_id",
            "title",
            "state",
            "priority",
            "task_type",
            "created_at",
            "updated_at",
            "description",
            "parent_task_id",
            "created_in_session_id",
            "claimed_by_session_id",
            "delegated_to_session_id",
            "delegated_by_session_id",
            "delegation_reason",
            "delegated_at",
            "closed_in_session_id",
            "closed_commit_sha",
            "closed_at",
            "labels",
            "closed_reason",
            "review_status",
            "review_feedback",
            "category",
            "validation_criteria",
            "review_fail_count",
            "review_epoch",
            "validation_override_reason",
            "merge_in_progress",
            "blocked_by_merge",
            "commits",
            "escalated_at",
            "escalation_reason",
            "is_escalated",
            "seq_num",
            "path_cache",
            "start_date",
            "due_date",
            "assigned_agent",
            "implementation_domain",
            "additional_skills",
            "id",
            "dependencies",
            "candidate_sent_at",
            "receipts",
            "attestations",
        ];
        assert_eq!(keys, expected);
        assert_eq!(full["ref"], "#3");
        assert_eq!(full["project_id"], PROJECT);
        assert_eq!(full["candidate_sent_at"], Value::Null);
        assert_eq!(full["receipts"], json!([]));
        assert_eq!(full["attestations"], json!([]));
        let row = &full["dependencies"]["blocked_by"][0];
        assert_eq!(row["task_id"], BLOCKED);
        assert_eq!(row["depends_on"], BLOCKER);
        assert_eq!(row["dep_type"], "blocks");
        assert_eq!(full["dependencies"]["blocking"], json!([]));

        // Comments page in creation order with a separate total (tasks_comment_routes.py:42-71).
        for (id, second, body) in [("c3", 3, "third"), ("c1", 1, "first"), ("c2", 2, "second")] {
            let id = format!("50000000-0000-0000-0000-0000000000{id}");
            client
                .execute(
                    "INSERT INTO task_comments (id, task_id, author, author_type, body, created_at, updated_at)
                     VALUES ($1::text::uuid, $2::text::uuid, 'reviewer', 'session', $3,
                        TIMESTAMPTZ '2026-01-01 00:00:00+00' + $4::integer * INTERVAL '1 second',
                        TIMESTAMPTZ '2026-01-01 00:00:00+00' + $4::integer * INTERVAL '1 second')",
                    &[&id, &ROOT, &body, &second],
                )
                .await?;
        }
        let comment = |id: &str, second: u8, body: &str| {
            let at = format!("2026-01-01T00:00:0{second}+00:00");
            json!({
                "id": format!("50000000-0000-0000-0000-0000000000{id}"), "task_id": ROOT,
                "parent_comment_id": null, "author": "reviewer", "author_type": "session",
                "body": body, "created_at": at, "updated_at": at
            })
        };
        assert_eq!(
            task_comments(&client, ROOT, 2, 0).await?,
            json!({"comments": [comment("c1", 1, "first"), comment("c2", 2, "second")], "count": 2, "total": 3}),
        );
        assert_eq!(
            task_comments(&client, ROOT, 2, 2).await?,
            json!({"comments": [comment("c3", 3, "third")], "count": 1, "total": 3}),
        );
        Ok(())
    })
}

/// `<project>#N` (#26234, e4a909d60c): any reference holding a `#` is a sequence reference.
/// Storage splits at the first `#`, reads the suffix as `int()`, and only then checks the
/// qualifier against the scoped project's name (storage/tasks/_id.py:60-83). Without a
/// project, storage `get_task` refuses it before any lookup (storage/tasks/_read.py:25-29).
#[test]
fn qualified_references_resolve_only_in_their_own_project() -> Result<()> {
    with_database(async |client| {
        for reference in ["seed-primary#3", "seed-primary# +3 ", "#3", "3"] {
            assert_eq!(
                get_task(&client, reference, PROJECT, true).await?["id"],
                BLOCKED,
                "{reference}"
            );
        }
        for (reference, error) in [
            (
                "seed-other#1",
                "Task reference 'seed-other#1' does not match scoped project 'seed-primary'",
            ),
            (
                "Seed-primary#3",
                "Task reference 'Seed-primary#3' does not match scoped project 'seed-primary'",
            ),
            ("seed-other#x", "Invalid seq_num format: seed-other#x"),
            ("seed#primary#3", "Invalid seq_num format: seed#primary#3"),
            (
                "seed-other#0",
                "Invalid seq_num: seed-other#0 (must be positive)",
            ),
            (
                "seed-primary#9090",
                "Task seed-primary#9090 not found in project",
            ),
        ] {
            assert_eq!(
                get_task(&client, reference, PROJECT, true).await?,
                json!({"error": error, "found": false}),
                "{reference}"
            );
        }
        assert_eq!(
            get_task(&client, "seed-other#1", FOREIGN_PROJECT, true).await?["id"],
            FOREIGN
        );
        let unknown_project = "10000000-0000-0000-0000-0000000000ff";
        assert_eq!(
            get_task(&client, "seed-primary#3", unknown_project, true).await?,
            json!({
                "error": "Task reference 'seed-primary#3' has no scoped project",
                "found": false,
            }),
        );
        assert_eq!(
            get_task_sessions(&client, "seed-primary#3").await?,
            json!({"error": "Task seed-primary#3 requires project_id for seq_num lookup"}),
        );
        Ok(())
    })
}

/// `Task.to_dict` as GET /api/tasks/{id} recorded it, without the route's owner reference:
/// an agent reads the answer as JSON text, so the key order is part of it.
#[test]
fn the_full_task_keeps_pythons_key_order() -> Result<()> {
    with_database(async |client| {
        let project = "0d1ba09c-adbb-5592-a7b5-53e7534b6ebc";
        let case = case!("tasks_http_get_uuid");
        replay(&client, case, project).await?;
        let mut body = serde_json::from_str::<Value>(case.1)?["response"]["body"].clone();
        // The last key, so removing it moves no other key.
        body.as_object_mut()
            .map(|map| map.remove("owner_session_ref"));
        let mut full = get_task(
            &client,
            "d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e0501",
            project,
            false,
        )
        .await?;
        if let Some(map) = full.as_object_mut() {
            map.retain(|key, _| body.get(key).is_some());
        }
        assert_eq!(full, body);
        assert_eq!(full.to_string(), body.to_string());
        Ok(())
    })
}

const ATTESTED: &str = "c5ea7dd0-e6c4-5a8a-b779-cd2924f6f2f1";

/// Replay the recorded attestation case and return its recorded records. The seed stores
/// `created_at` as `+00:00`, which Python answers as `Z`; every writer of a body stores `Z`
/// (docs/port/record.md), so the replay stores what they store.
async fn attested(client: &Client) -> Result<Value> {
    seed_machines(client).await?;
    let (name, json, sql) = case!("tasks_mcp_list_attestations_ok");
    let sql = sql.replace("'2026-01-01T00:00:00+00:00'", "'2026-01-01T00:00:00Z'");
    replay(client, (name, json, sql.as_str()), ATTESTED).await?;
    Ok(recorded(json)["result"]["attestations"].clone())
}

#[test]
fn full_attestations_keep_pythons_key_order() -> Result<()> {
    with_database(async |client| {
        let expected = attested(&client).await?;
        let answer = get_task(&client, "#1", ATTESTED, false).await?["attestations"].clone();
        assert_eq!(answer, expected);
        assert_eq!(answer.to_string(), expected.to_string());
        Ok(())
    })
}

#[test]
fn brief_attestations_keep_pythons_key_order() -> Result<()> {
    with_database(async |client| {
        let mut expected = attested(&client).await?;
        // `model_dump(include=...)` keeps the model's field order
        // (`mcp_proxy/tools/tasks/_formatters.py:189-203`).
        let brief = [
            "kind",
            "result",
            "summary",
            "reference",
            "supersedes_id",
            "id",
            "sequence",
            "session_id",
        ];
        for record in expected.as_array_mut().into_iter().flatten() {
            if let Some(map) = record.as_object_mut() {
                map.retain(|key, _| brief.contains(&key.as_str()));
            }
        }
        let answer = get_task(&client, "#1", ATTESTED, true).await?["attestations"].clone();
        assert_eq!(answer, expected);
        assert_eq!(answer.to_string(), expected.to_string());
        Ok(())
    })
}

#[test]
fn get_session_tasks_matches_python() -> Result<()> {
    with_database(async |client| {
        seed_machines(&client).await?;
        let linked = case!("tasks_mcp_get_session_tasks_ok");
        replay(&client, linked, "fe6174d8-2c4a-57f6-a867-6d14f5bbefed").await?;
        let session = "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5e03";
        let expected = recorded(linked.1)["result"].clone();
        assert_eq!(
            get_session_tasks(&client, Some(session), None).await?,
            expected
        );
        // The caller's context session is the default (tasks/_session.py:184).
        assert_eq!(
            get_session_tasks(&client, None, Some(session)).await?,
            expected
        );
        assert_eq!(
            get_session_tasks(&client, Some(session), Some(SESSION)).await?,
            expected
        );
        assert_eq!(
            get_session_tasks(&client, None, None).await?,
            json!({"error": "No session_id provided and no session context available."}),
        );

        let touched = case!("tasks_mcp_get_task_sessions_ok");
        replay(&client, touched, "5a56f158-f4a5-59da-97f4-4f7e5811570a").await?;
        assert_eq!(
            get_task_sessions(&client, "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5c41").await?,
            recorded(touched.1)["result"],
        );
        Ok(())
    })
}

#[test]
fn get_worked_on_task_matches_python() -> Result<()> {
    with_database(async |client| {
        client
            .batch_execute(include_str!("fixtures/worked_on.sql"))
            .await?;
        // SessionTaskManager.get_worked_on_task followed by Task.to_dict on the same seed.
        let cases: Vec<Value> =
            serde_json::from_str(include_str!("fixtures/worked_on_python.json"))?;
        let project = Uuid::parse_str("76244000-0000-4000-8000-000000000003")?;
        for case in cases {
            let name = case["name"].as_str().expect("case name");
            let session = case["session_id"].as_str().expect("case session ID");
            let task_id = case["task_id"].as_str();
            let actual = get_worked_on_task(&client, session, project, task_id)
                .await?
                .map_or(Value::Null, Value::Object);
            assert_eq!(actual, case["result"], "{name}");
        }
        Ok(())
    })
}

#[test]
fn files_and_artifacts_match_python() -> Result<()> {
    with_database(async |client| {
        let files = case!("tasks_ops_get_affected_files_ok");
        replay(&client, files, "fb45fe63-df56-53c7-9ef5-11066231c3f0").await?;
        assert_eq!(
            get_affected_files(&client, "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6a21").await?,
            recorded(files.1)["result"],
        );

        let overlaps = case!("tasks_ops_find_file_overlaps_ok");
        replay(&client, overlaps, "85086757-20f0-5af7-aee5-6f888a95d90c").await?;
        let ids = [
            "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6a31",
            "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6a32",
            "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6a33",
        ];
        assert_eq!(
            find_file_overlaps(&client, &ids).await?,
            recorded(overlaps.1)["result"]
        );

        // Pairs sort their ids and appear in file-path order (task_affected_files.py:163-200).
        for (task, path) in [
            (BLOCKER, "a/x.py"),
            (ROOT, "a/x.py"),
            (BLOCKER, "b/y.py"),
            (CHILD, "b/y.py"),
            (ROOT, "b/y.py"),
            (CHILD, "c/z.py"),
        ] {
            client
                .execute(
                    "INSERT INTO task_affected_files (task_id, file_path, annotation_source)
                     VALUES ($1::text::uuid, $2, 'manual')",
                    &[&task, &path],
                )
                .await?;
        }
        let pair = |a: &str, b: &str, files: &[&str]| json!({"task_a": a, "task_b": b, "shared_files": files, "overlap_count": files.len()});
        assert_eq!(
            find_file_overlaps(&client, &[BLOCKER, CHILD, ROOT]).await?,
            json!({
                "task_count": 3,
                "overlapping_pairs": 3,
                "overlaps": [
                    pair(ROOT, BLOCKER, &["a/x.py", "b/y.py"]),
                    pair(ROOT, CHILD, &["b/y.py"]),
                    pair(CHILD, BLOCKER, &["b/y.py"]),
                ],
            }),
        );
        assert_eq!(
            find_file_overlaps(&client, &[ROOT]).await?,
            json!({"task_count": 1, "overlapping_pairs": 0, "overlaps": []}),
        );

        let artifacts = case!("tasks_ops_get_artifacts_ok");
        replay(&client, artifacts, "7b387ac7-8bf4-5b01-aaa5-6d85e282382e").await?;
        assert_eq!(
            get_artifacts(&client, "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6ad1").await?,
            recorded(artifacts.1)["result"],
        );
        assert_eq!(get_artifacts(&client, ROOT).await?, json!({}));
        Ok(())
    })
}

/// Python oracle output for the fixture repository (`get_task_diff_page_async` at the
/// branch base, commits `first` and `second` linked).
const DIFF_VECTORS: &str = r#"{
 "first":"7227d4b46b03f937f9984932349cc5ac6e67e898",
 "second":"dd54909abedc6f756c950d3d1fc367547e5bff64",
 "third":"eb77ef01fe0de4a5d81e0b5ec73e5dedac412b37",
 "full":{"content":{"encoding":"utf-8","text":"diff --git a/notes.txt b/notes.txt\nnew file mode 100644\nindex 0000000..4a58007\n--- /dev/null\n+++ b/notes.txt\n@@ -0,0 +1 @@\n+alpha\n\ndiff --git a/dir/accent.txt b/dir/accent.txt\nnew file mode 100644\nindex 0000000..aa8cb0a\n--- /dev/null\n+++ b/dir/accent.txt\n@@ -0,0 +1 @@\n+accent été\ndiff --git a/notes.txt b/notes.txt\nindex 4a58007..fbbee86 100644\n--- a/notes.txt\n+++ b/notes.txt\n@@ -1 +1,2 @@\n alpha\n+beta\n"},"byte_start":0,"byte_end":407,"total_bytes":407,"complete":true,"commits":{"items":["7227d4b46b03f937f9984932349cc5ac6e67e898","dd54909abedc6f756c950d3d1fc367547e5bff64"],"cursor_offset":0,"cursor_limit":100,"cursor_end":2,"total":2,"complete":true},"manifest":{"items":[{"commit":"7227d4b46b03f937f9984932349cc5ac6e67e898","status":"A","path":{"encoding":"utf-8","text":"notes.txt"},"path_selector":"zFtYBGfMyUxHXuTs8QEFS92OoVJEhQYrLyhcyliM_IA","lines_added":1,"lines_deleted":0},{"commit":"dd54909abedc6f756c950d3d1fc367547e5bff64","status":"A","path":{"encoding":"utf-8","text":"dir/accent.txt"},"path_selector":"zEerY7fEjzco2RSW8_C-RLq03qkarJfnOG3O37zVQBU","lines_added":1,"lines_deleted":0},{"commit":"dd54909abedc6f756c950d3d1fc367547e5bff64","status":"M","path":{"encoding":"utf-8","text":"notes.txt"},"path_selector":"9sdrNfkj767Lbej3588nhhZnL_Tn6ypUuF_W74funkI","lines_added":1,"lines_deleted":0}],"cursor_offset":0,"cursor_limit":200,"cursor_end":3,"total":3,"complete":true},"snapshot_hash":"b5a6f51596144d14494a997f83ec69b61249f2fbeffeb664ea6d33a2731bee0c","view_hash":"16be6eeca78896b19dc6d934dedc9c152640b02738c42eee5851a3f6db2d4857"},
 "head":{"content":{"encoding":"utf-8","text":"diff --git a/notes.txt b/notes.txt\nnew file mode 100644\nindex 00"},"byte_start":0,"byte_end":64,"total_bytes":407,"complete":false,"commits":{"items":["7227d4b46b03f937f9984932349cc5ac6e67e898","dd54909abedc6f756c950d3d1fc367547e5bff64"],"cursor_offset":0,"cursor_limit":100,"cursor_end":2,"total":2,"complete":true},"manifest":{"items":[{"commit":"7227d4b46b03f937f9984932349cc5ac6e67e898","status":"A","path":{"encoding":"utf-8","text":"notes.txt"},"path_selector":"zFtYBGfMyUxHXuTs8QEFS92OoVJEhQYrLyhcyliM_IA","lines_added":1,"lines_deleted":0},{"commit":"dd54909abedc6f756c950d3d1fc367547e5bff64","status":"A","path":{"encoding":"utf-8","text":"dir/accent.txt"},"path_selector":"zEerY7fEjzco2RSW8_C-RLq03qkarJfnOG3O37zVQBU","lines_added":1,"lines_deleted":0},{"commit":"dd54909abedc6f756c950d3d1fc367547e5bff64","status":"M","path":{"encoding":"utf-8","text":"notes.txt"},"path_selector":"9sdrNfkj767Lbej3588nhhZnL_Tn6ypUuF_W74funkI","lines_added":1,"lines_deleted":0}],"cursor_offset":0,"cursor_limit":200,"cursor_end":3,"total":3,"complete":true},"snapshot_hash":"b5a6f51596144d14494a997f83ec69b61249f2fbeffeb664ea6d33a2731bee0c","view_hash":"16be6eeca78896b19dc6d934dedc9c152640b02738c42eee5851a3f6db2d4857"},
 "next":{"content":{"encoding":"utf-8","text":"00000..4a58007\n--- /dev/null\n+++ b/notes.txt\n@@ -0,0 +1 @@\n+alph"},"byte_start":64,"byte_end":128,"total_bytes":407,"complete":false,"commits":{"items":["7227d4b46b03f937f9984932349cc5ac6e67e898","dd54909abedc6f756c950d3d1fc367547e5bff64"],"cursor_offset":0,"cursor_limit":100,"cursor_end":2,"total":2,"complete":true},"manifest":{"items":[{"commit":"7227d4b46b03f937f9984932349cc5ac6e67e898","status":"A","path":{"encoding":"utf-8","text":"notes.txt"},"path_selector":"zFtYBGfMyUxHXuTs8QEFS92OoVJEhQYrLyhcyliM_IA","lines_added":1,"lines_deleted":0},{"commit":"dd54909abedc6f756c950d3d1fc367547e5bff64","status":"A","path":{"encoding":"utf-8","text":"dir/accent.txt"},"path_selector":"zEerY7fEjzco2RSW8_C-RLq03qkarJfnOG3O37zVQBU","lines_added":1,"lines_deleted":0},{"commit":"dd54909abedc6f756c950d3d1fc367547e5bff64","status":"M","path":{"encoding":"utf-8","text":"notes.txt"},"path_selector":"9sdrNfkj767Lbej3588nhhZnL_Tn6ypUuF_W74funkI","lines_added":1,"lines_deleted":0}],"cursor_offset":0,"cursor_limit":200,"cursor_end":3,"total":3,"complete":true},"snapshot_hash":"b5a6f51596144d14494a997f83ec69b61249f2fbeffeb664ea6d33a2731bee0c","view_hash":"16be6eeca78896b19dc6d934dedc9c152640b02738c42eee5851a3f6db2d4857"},
 "missing_tokens":{"success":false,"error_code":"snapshot_required","error":"snapshot_hash and view_hash are required when any cursor is nonzero"},
 "changed_snapshot":{"success":false,"error_code":"snapshot_changed","error":"the task diff snapshot changed between pages"},
 "split_offset":274,
 "split":{"content":{"encoding":"utf-8","text":"nt "},"byte_start":274,"byte_end":277,"total_bytes":407,"complete":false,"commits":{"items":["7227d4b46b03f937f9984932349cc5ac6e67e898","dd54909abedc6f756c950d3d1fc367547e5bff64"],"cursor_offset":0,"cursor_limit":100,"cursor_end":2,"total":2,"complete":true},"manifest":{"items":[{"commit":"7227d4b46b03f937f9984932349cc5ac6e67e898","status":"A","path":{"encoding":"utf-8","text":"notes.txt"},"path_selector":"zFtYBGfMyUxHXuTs8QEFS92OoVJEhQYrLyhcyliM_IA","lines_added":1,"lines_deleted":0},{"commit":"dd54909abedc6f756c950d3d1fc367547e5bff64","status":"A","path":{"encoding":"utf-8","text":"dir/accent.txt"},"path_selector":"zEerY7fEjzco2RSW8_C-RLq03qkarJfnOG3O37zVQBU","lines_added":1,"lines_deleted":0},{"commit":"dd54909abedc6f756c950d3d1fc367547e5bff64","status":"M","path":{"encoding":"utf-8","text":"notes.txt"},"path_selector":"9sdrNfkj767Lbej3588nhhZnL_Tn6ypUuF_W74funkI","lines_added":1,"lines_deleted":0}],"cursor_offset":0,"cursor_limit":200,"cursor_end":3,"total":3,"complete":true},"snapshot_hash":"b5a6f51596144d14494a997f83ec69b61249f2fbeffeb664ea6d33a2731bee0c","view_hash":"16be6eeca78896b19dc6d934dedc9c152640b02738c42eee5851a3f6db2d4857"},
 "commit_view":{"content":{"encoding":"utf-8","text":"diff --git a/notes.txt b/notes.txt\nnew file mode 100644\nindex 0000000..4a58007\n--- /dev/null\n+++ b/notes.txt\n@@ -0,0 +1 @@\n+alpha\n"},"byte_start":0,"byte_end":130,"total_bytes":130,"complete":true,"commits":{"items":["7227d4b46b03f937f9984932349cc5ac6e67e898","dd54909abedc6f756c950d3d1fc367547e5bff64"],"cursor_offset":0,"cursor_limit":100,"cursor_end":2,"total":2,"complete":true},"manifest":{"items":[],"cursor_offset":0,"cursor_limit":0,"cursor_end":0,"total":3,"complete":false},"snapshot_hash":"b5a6f51596144d14494a997f83ec69b61249f2fbeffeb664ea6d33a2731bee0c","view_hash":"5da634528f32dade20ca0fbb47e0cb94bc1eb3a294d593ded604d10181c7d381"},
 "not_linked":{"success":false,"error_code":"commit_not_linked","error":"commit is not linked to the task"},
 "bad_limit":{"success":false,"error_code":"invalid_paging_argument","error":"limit_bytes must be between 4 and 30000","details":{"parameter":"limit_bytes","minimum":4,"maximum":30000,"actual":3}},
 "bad_commit_text":{"success":false,"error_code":"invalid_commit","error":"invalid commit SHA: 'xyz'"},
 "missing_cwd":{"success":false,"error_code":"invalid_commit","error":"commit does not resolve: 7227d4b46b03f937f9984932349cc5ac6e67e898"}
}"#;

/// A canonical temporary directory removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let name = format!(
            "gtasks-detail-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir(&path).expect("scratch dir");
        Self(path.canonicalize().expect("canonical scratch"))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The oracle's isolated Git environment (`run_diff_oracle.sh`).
fn oracle_env(home: &Path) -> Vec<(String, String)> {
    let home = home.to_str().expect("utf-8 path").to_owned();
    let mut env = vec![
        ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
        ("GIT_CONFIG_NOSYSTEM".to_owned(), "1".to_owned()),
        ("GIT_CONFIG_GLOBAL".to_owned(), format!("{home}/gitconfig")),
        ("GIT_OPTIONAL_LOCKS".to_owned(), "0".to_owned()),
        ("HOME".to_owned(), home),
    ];
    for role in ["AUTHOR", "COMMITTER"] {
        env.push((format!("GIT_{role}_NAME"), "Oracle".to_owned()));
        env.push((
            format!("GIT_{role}_EMAIL"),
            "oracle@example.invalid".to_owned(),
        ));
        env.push((
            format!("GIT_{role}_DATE"),
            "2026-01-01T00:00:00+00:00".to_owned(),
        ));
    }
    env
}

/// Build the oracle repository under `home` and return its three commit SHAs.
fn build_repo(home: &Path) -> (PathBuf, [String; 3]) {
    std::fs::write(home.join("gitconfig"), "").unwrap();
    let repo = home.join("repo");
    std::fs::create_dir(&repo).unwrap();
    let env = oracle_env(home);
    let git = |args: &[&str]| -> String {
        let output = Command::new("/usr/bin/git")
            .args(args)
            .current_dir(&repo)
            .env_clear()
            .envs(env.iter().map(|(k, v)| (k, v)))
            .output()
            .expect("fixture git");
        assert!(output.status.success(), "fixture git {args:?} failed");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-q", "-b", "trunk"]);
    std::fs::write(repo.join("notes.txt"), "alpha\n").unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "first"]);
    let first = git(&["rev-parse", "HEAD"]);
    std::fs::write(repo.join("notes.txt"), "alpha\nbeta\n").unwrap();
    std::fs::create_dir(repo.join("dir")).unwrap();
    std::fs::write(repo.join("dir/accent.txt"), "accent été\n").unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "second"]);
    let second = git(&["rev-parse", "HEAD"]);
    std::fs::write(repo.join("unlinked.txt"), "gamma\n").unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "third"]);
    let third = git(&["rev-parse", "HEAD"]);
    (repo, [first, second, third])
}

/// Links ROOT to one commit of a checkout on MACHINE, with one manual and one stale observed
/// file, and binds `update_observed_files` as the daemon of MACHINE.
async fn observed_files_registry(client: &Client, url: &str, home: &Path) -> Result<ToolRegistry> {
    let (repo, [_, linked, _]) = build_repo(home);
    let repo = repo.to_str().expect("UTF-8 fixture path");
    seed_machines(client).await?;
    client
        .execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path)
             VALUES ($1::text::uuid, $2::text::uuid, $3)",
            &[&MACHINE, &PROJECT, &repo],
        )
        .await?;
    client
        .execute(
            "UPDATE tasks SET commits = $2::jsonb WHERE id = $1::text::uuid",
            &[&ROOT, &json!([linked])],
        )
        .await?;
    client
        .execute(
            "INSERT INTO task_affected_files (task_id, file_path, annotation_source)
             VALUES ($1::text::uuid, 'notes.txt', 'manual'),
                    ($1::text::uuid, 'old.txt', 'observed')",
            &[&ROOT],
        )
        .await?;
    let pool = Arc::new(Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-observed-files-test".to_owned(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?);
    let git = Arc::new(DaemonGit::with_environment(oracle_env(home)));
    Ok(ToolRegistry::new(compose(
        observed_files_candidate_fragments(pool, git, MACHINE.to_owned()),
    ))?)
}

/// `session` as the gateway verifies it: the machine is the dispatching daemon's own.
fn verified_session(session: &str) -> ToolContext {
    ToolContext {
        session_id: Some(session.to_owned()),
        project_id: Some(PROJECT.to_owned()),
        machine_id: Some(MACHINE.to_owned()),
        caller: Some(ToolCaller::Session {
            session_id: session.to_owned(),
            user_id: None,
            project_id: PROJECT.to_owned(),
        }),
        ..ToolContext::default()
    }
}

/// ROOT's affected files with their sources, by path.
async fn root_files(client: &Client) -> Result<Vec<(String, String)>> {
    Ok(client
        .query(
            "SELECT file_path, annotation_source FROM task_affected_files
             WHERE task_id = $1::text::uuid ORDER BY file_path",
            &[&ROOT],
        )
        .await?
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect())
}

/// The daemon's own machine in the context proves nothing about the session: its stored row does.
#[test]
fn observed_files_mcp_refuses_a_session_that_is_not_stored_on_this_machine() -> Result<()> {
    let scratch = Scratch::new();
    with_database_url(async |client, url| {
        let registry = observed_files_registry(&client, &url, &scratch.0).await?;
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status,
                    seq_num, had_edits, message_count, turn_count, tool_call_count)
                 VALUES ($1::text::uuid, 'detail-other-machine', $2::text::uuid, 'claude',
                    $3::text::uuid, 'active', 2, FALSE, 0, 0, 0)",
                &[&OTHER_MACHINE_SESSION, &OTHER_MACHINE, &PROJECT],
            )
            .await?;
        let before = root_files(&client).await?;
        for (session, refusal) in [
            (
                OTHER_MACHINE_SESSION,
                format!(
                    "session {OTHER_MACHINE_SESSION} belongs to machine {OTHER_MACHINE}, not current machine {MACHINE}"
                ),
            ),
            (
                UNSTORED_SESSION,
                format!("session {UNSTORED_SESSION} has no machine_id for project checkout"),
            ),
        ] {
            let answer = registry
                .call(
                    TASKS_SERVER,
                    "update_observed_files",
                    verified_session(session),
                    json!({"task_id": ROOT}),
                )
                .await;
            assert_eq!(
                root_files(&client).await?,
                before,
                "session {session} wrote files"
            );
            let Err(ToolError::Failed { message, .. }) = answer else {
                panic!("session {session} was not refused: {answer:?}");
            };
            assert_eq!(message, refusal);
        }
        Ok(())
    })
}

/// Python takes the project from the task a UUID names, and this daemon's machine has the checkout.
#[test]
fn observed_files_mcp_serves_an_operator_without_a_session_or_project() -> Result<()> {
    let scratch = Scratch::new();
    with_database_url(async |client, url| {
        let registry = observed_files_registry(&client, &url, &scratch.0).await?;
        let context = ToolContext {
            machine_id: Some(MACHINE.to_owned()),
            caller: Some(ToolCaller::ApiKey {
                user_id: "operator".to_owned(),
            }),
            ..ToolContext::default()
        };
        let response = registry
            .call(
                TASKS_SERVER,
                "update_observed_files",
                context,
                json!({"task_id": ROOT, "require_commits": true}),
            )
            .await?;
        assert_eq!(
            response,
            json!({
                "task_id": ROOT,
                "commits_processed": 1,
                "files_observed": 2,
                "files": ["dir/accent.txt", "notes.txt"]
            })
        );
        Ok(())
    })
}

/// A call without a session, in the task's project or a named one, still needs this machine and
/// a checkout registered on it.
#[test]
fn observed_files_mcp_refuses_an_operator_outside_this_machines_checkout() -> Result<()> {
    let scratch = Scratch::new();
    with_database_url(async |client, url| {
        let registry = observed_files_registry(&client, &url, &scratch.0).await?;
        let call = async |machine: &str, project: Option<&str>| {
            let context = ToolContext {
                machine_id: Some(machine.to_owned()),
                project_id: project.map(str::to_owned),
                caller: Some(ToolCaller::ApiKey {
                    user_id: "operator".to_owned(),
                }),
                ..ToolContext::default()
            };
            registry
                .call(
                    TASKS_SERVER,
                    "update_observed_files",
                    context,
                    json!({"task_id": ROOT}),
                )
                .await
        };
        let before = root_files(&client).await?;
        for project in [None, Some(PROJECT)] {
            let answer = call(OTHER_MACHINE, project).await;
            let Err(ToolError::Failed { message, .. }) = answer else {
                panic!("{project:?} was not refused: {answer:?}");
            };
            assert_eq!(
                message,
                format!(
                    "the call belongs to machine {OTHER_MACHINE}, not current machine {MACHINE}"
                )
            );
        }
        let moved = client
            .execute(
                "UPDATE project_checkouts SET machine_id = $1::text::uuid
                 WHERE project_id = $2::text::uuid",
                &[&OTHER_MACHINE, &PROJECT],
            )
            .await?;
        assert_eq!(moved, 1);
        for project in [None, Some(PROJECT)] {
            assert_eq!(
                call(MACHINE, project).await?,
                json!({
                    "task_id": ROOT,
                    "commits_processed": 0,
                    "files_observed": 0,
                    "files": [],
                    "error": "No repository path available for task project"
                }),
                "{project:?}"
            );
        }
        assert_eq!(root_files(&client).await?, before);
        Ok(())
    })
}

#[test]
fn observed_files_mcp_replaces_only_observed_paths_from_linked_commits() -> Result<()> {
    let scratch = Scratch::new();
    with_database_url(async |client, url| {
        let registry = observed_files_registry(&client, &url, &scratch.0).await?;
        let context = verified_session(SESSION);
        let response = registry
            .call(
                TASKS_SERVER,
                "update_observed_files",
                context.clone(),
                json!({"task_id": ROOT, "require_commits": true}),
            )
            .await
            .expect("the dormant candidate handles update_observed_files");
        assert_eq!(
            response,
            json!({
                "task_id": ROOT,
                "commits_processed": 1,
                "files_observed": 2,
                "files": ["dir/accent.txt", "notes.txt"]
            })
        );
        assert_eq!(
            root_files(&client).await?,
            [
                ("dir/accent.txt".to_owned(), "observed".to_owned()),
                ("notes.txt".to_owned(), "manual".to_owned()),
            ]
        );
        for (arguments, expected) in [
            (
                json!({"task_id": CHILD}),
                json!({"task_id": CHILD, "commits_processed": 0, "files_observed": 0, "files": []}),
            ),
            (
                json!({"task_id": CHILD, "require_commits": true}),
                json!({"error": "No linked commits found for task. Commits are required for this action."}),
            ),
        ] {
            assert_eq!(
                registry
                    .call(
                        TASKS_SERVER,
                        "update_observed_files",
                        context.clone(),
                        arguments,
                    )
                    .await?,
                expected
            );
        }
        Ok(())
    })
}

fn block_on<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(future)
}

#[test]
fn task_diff_matches_python() {
    let vectors: Value = serde_json::from_str(DIFF_VECTORS).unwrap();
    let scratch = Scratch::new();
    let (repo, shas) = build_repo(&scratch.0);
    // Fixture drift shows here, before any pager comparison.
    assert_eq!(
        shas,
        [&vectors["first"], &vectors["second"], &vectors["third"]]
            .map(|v| v.as_str().unwrap().to_owned())
    );
    let [first, second, third] = shas;
    let git = DaemonGit::with_environment(oracle_env(&scratch.0));
    let linked = [first.clone(), second];
    let page = |request: DiffRequest| {
        let git = &git;
        let repo = &repo;
        let linked = &linked;
        async move {
            match task_diff_page(git, repo, linked, &request).await {
                Ok(page) => page,
                Err(error) => error.as_json(),
            }
        }
    };
    block_on(async {
        assert_eq!(page(DiffRequest::default()).await, vectors["full"]);
        let head = page(DiffRequest {
            limit_bytes: 64,
            ..DiffRequest::default()
        })
        .await;
        assert_eq!(head, vectors["head"]);
        let tokens = |offset: i64, limit: i64| DiffRequest {
            offset_bytes: offset,
            limit_bytes: limit,
            snapshot_hash: Some(
                vectors["head"]["snapshot_hash"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            ),
            view_hash: Some(vectors["head"]["view_hash"].as_str().unwrap().to_owned()),
            ..DiffRequest::default()
        };
        assert_eq!(page(tokens(64, 64)).await, vectors["next"]);
        assert_eq!(
            page(DiffRequest {
                offset_bytes: 64,
                limit_bytes: 64,
                ..DiffRequest::default()
            })
            .await,
            vectors["missing_tokens"],
        );
        assert_eq!(
            page(DiffRequest {
                snapshot_hash: Some("0".repeat(64)),
                ..tokens(64, 64)
            })
            .await,
            vectors["changed_snapshot"],
        );
        // A page boundary inside a UTF-8 sequence ends before it (byte_end 277, not 278).
        assert_eq!(page(tokens(274, 4)).await, vectors["split"]);
        assert_eq!(
            page(DiffRequest {
                commit: Some(first.clone()),
                manifest_limit: 0,
                ..DiffRequest::default()
            })
            .await,
            vectors["commit_view"],
        );
        assert_eq!(
            page(DiffRequest {
                commit: Some(third),
                ..DiffRequest::default()
            })
            .await,
            vectors["not_linked"],
        );
        assert_eq!(
            page(DiffRequest {
                limit_bytes: 3,
                ..DiffRequest::default()
            })
            .await,
            vectors["bad_limit"],
        );
        assert_eq!(
            page(DiffRequest {
                commit: Some("xyz".to_owned()),
                ..DiffRequest::default()
            })
            .await,
            vectors["bad_commit_text"],
        );
        // An unavailable checkout reads as an unresolvable commit, as in Python
        // (coordinator ruling for commit 3).
        let absent = scratch.0.join("absent");
        let missing = task_diff_page(&git, &absent, &linked, &DiffRequest::default()).await;
        assert_eq!(
            missing.map_err(|error| error.as_json()),
            Err(vectors["missing_cwd"].clone())
        );
    });
}

#[cfg(unix)]
#[test]
fn git_refuses_outside_machine_and_project_before_spawn() -> Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let scratch = Scratch::new();
    let root = scratch.0.clone();
    let (repo, [first, second, _]) = build_repo(&root);
    let outside = root.join("outside");
    let overlay = root.join("overlay");
    let foreign_overlay = root.join("foreign-overlay");
    for dir in [&outside, &overlay, &foreign_overlay] {
        std::fs::create_dir(dir)?;
    }
    symlink(&outside, repo.join("escape"))?;
    let bin = root.join("bin");
    std::fs::create_dir(&bin)?;
    let spawn_log = root.join("spawns");
    let wrapper = bin.join("git");
    std::fs::write(
        &wrapper,
        "#!/bin/sh\necho x >> \"$GOBBY_SPAWN_LOG\"\nexec /usr/bin/git \"$@\"\n",
    )?;
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))?;
    let mut env = oracle_env(&root);
    env[0].1 = format!("{}:/usr/bin:/bin", bin.display());
    env.push((
        "GOBBY_SPAWN_LOG".to_owned(),
        spawn_log.display().to_string(),
    ));
    // Git's own per-process trace names the resolved binary and each process's runtime,
    // so a deadline failure says which call was slow without adding a process.
    let trace = root.join("trace2.json");
    env.push(("GIT_TRACE2_EVENT".to_owned(), trace.display().to_string()));
    let git = DaemonGit::with_environment(env);
    let spawns = || {
        std::fs::read_to_string(&spawn_log)
            .map(|log| log.lines().count())
            .unwrap_or(0)
    };
    let timings = || {
        let log = std::fs::read_to_string(&trace).unwrap_or_default();
        let events: Vec<Value> = log
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        let mut report = String::from("git processes (sid, argv, exit t_abs seconds):");
        for start in events.iter().filter(|event| event["event"] == "start") {
            let exit = events
                .iter()
                .find(|event| event["event"] == "exit" && event["sid"] == start["sid"]);
            report.push_str(&format!(
                "\n  {} {} {}",
                start["sid"],
                start["argv"],
                exit.map_or(Value::Null, |exit| exit["t_abs"].clone()),
            ));
        }
        // The wrapper logs before it execs Git, so a wrapper count above the traced
        // processes means a spawn stalled before Git's own start.
        format!("wrapper spawns: {}\n{report}", spawns())
    };
    let text = |path: &Path| path.to_str().expect("utf-8 path").to_owned();

    with_database(async |client| {
        seed_machines(&client).await?;
        client
            .execute(
                "UPDATE tasks SET commits = $2::text::jsonb WHERE id = $1::text::uuid",
                &[&ROOT, &json!([first, second]).to_string()],
            )
            .await?;
        client
            .batch_execute(&format!(
                "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES
                    ('{MACHINE}', '{PROJECT}', '{repo}'),
                    ('{MACHINE}', '{FOREIGN_PROJECT}', '{gone}');
                 INSERT INTO worktrees (id, project_id, machine_id, worktree_path, status) VALUES
                    (gen_random_uuid(), '{PROJECT}', '{MACHINE}', '{overlay}', 'active'),
                    (gen_random_uuid(), '{PROJECT}', '{OTHER_MACHINE}', '{foreign}', 'active');",
                repo = text(&repo),
                gone = text(&root.join("gone")),
                overlay = text(&overlay),
                foreign = text(&foreign_overlay),
            ))
            .await?;
        let scope = |project_path: Option<&'static str>| CheckoutScope {
            task_id: ROOT,
            project_id: PROJECT,
            current_machine: MACHINE,
            caller_machine: Some(MACHINE),
            project_path,
        };
        let leak = |path: &Path| -> &'static str { Box::leak(text(path).into_boxed_str()) };

        // A validated checkout reaches Git.
        let started = std::time::Instant::now();
        let page = get_task_diff(
            &client,
            &git,
            &scope(Some(leak(&repo))),
            &DiffRequest::default(),
        )
        .await?;
        let elapsed = started.elapsed();
        assert_eq!(
            page["total_bytes"],
            407,
            "{page}\ncall took {elapsed:?}\n{}",
            timings()
        );
        assert!(spawns() > 0, "a valid checkout must spawn Git");
        let started = std::time::Instant::now();
        let page = get_task_diff(&client, &git, &scope(None), &DiffRequest::default()).await?;
        let elapsed = started.elapsed();
        assert_eq!(
            page["total_bytes"],
            407,
            "{page}\ncall took {elapsed:?}\n{}",
            timings()
        );
        assert_eq!(
            resolve_task_repo_path(&client, &scope(Some(leak(&overlay)))).await?,
            Ok(overlay.clone()),
        );
        // A `..` that stays inside the root is accepted with its spelling kept.
        let in_root = repo.join(".git/../.git/objects");
        assert_eq!(
            resolve_task_repo_path(&client, &scope(Some(leak(&in_root)))).await?,
            Ok(in_root.clone()),
        );
        let before = spawns();

        // Every refusal answers before any spawn (task_repo_paths.py:279-437,
        // workspace_machine_scope.py:15-69).
        let outside_message = "project_path is outside the task project repo and registered \
                               task/ancestor worktree or clone paths";
        let file = repo.join("notes.txt");
        let refusals = [
            (Some(leak(&outside)), outside_message.to_owned()),
            (Some(leak(&foreign_overlay)), outside_message.to_owned()),
            // `..` leaves the root although the spelling starts inside it.
            (
                Some(leak(&repo.join("../outside"))),
                outside_message.to_owned(),
            ),
            (
                Some(leak(&repo.join("escape"))),
                format!(
                    "project_path contains symlink component: {}",
                    text(&repo.join("escape"))
                ),
            ),
            (
                Some(leak(&repo.join("escape/.."))),
                format!(
                    "project_path contains symlink component: {}",
                    text(&repo.join("escape"))
                ),
            ),
            (
                Some(leak(&repo.join("absent"))),
                format!(
                    "project_path does not exist: {}",
                    text(&repo.join("absent"))
                ),
            ),
            (
                Some(leak(&file)),
                format!("project_path is not a directory: {}", text(&file)),
            ),
        ];
        for (project_path, message) in refusals {
            let scope = scope(project_path);
            assert_eq!(
                resolve_task_repo_path(&client, &scope).await?,
                Err(RepoPathRefusal::Path(message.clone())),
                "{project_path:?}"
            );
            assert_eq!(
                get_task_diff(&client, &git, &scope, &DiffRequest::default()).await?,
                json!({"error": message}),
            );
        }
        let foreign_machine = CheckoutScope {
            caller_machine: Some(OTHER_MACHINE),
            ..scope(Some(leak(&repo)))
        };
        assert_eq!(
            resolve_task_repo_path(&client, &foreign_machine).await?,
            Err(RepoPathRefusal::MachineMismatch(format!(
                "Project_checkout {PROJECT} belongs to machine {OTHER_MACHINE}, not current machine {MACHINE}"
            ))),
        );
        let refused =
            get_task_diff(&client, &git, &foreign_machine, &DiffRequest::default()).await?;
        assert!(refused.get("content").is_none(), "{refused}");
        let missing_root = CheckoutScope {
            task_id: FOREIGN,
            project_id: FOREIGN_PROJECT,
            ..scope(None)
        };
        assert_eq!(
            resolve_task_repo_path(&client, &missing_root).await?,
            Err(RepoPathRefusal::Path(format!(
                "project checkout root does not exist: {}",
                text(&root.join("gone"))
            ))),
        );
        let refused = get_task_diff(&client, &git, &missing_root, &DiffRequest::default()).await?;
        assert!(refused.get("content").is_none(), "{refused}");
        assert_eq!(spawns(), before, "a refused checkout spawned Git");
        Ok(())
    })
}

#[test]
fn suggestion_matches_python() -> Result<()> {
    with_database(async |client| {
        seed_machines(&client).await?;
        let suggest_ok = case!("tasks_mcp_suggest_next_task_ok");
        let case_project = "da5768aa-fdab-52ab-83a0-a11818c9e9d9";
        replay(&client, suggest_ok, case_project).await?;
        let actual = suggest_next_task(&client, case_project, &SuggestOptions::default()).await?;
        assert_eq!(actual, recorded(suggest_ok.1)["result"]);

        // Score is (4 - priority) * 110, +25 leaf, +10 category, + proximity; there is no
        // complexity bonus (task_readiness.py:353-398, 714-745).
        let alt =
            |r: &str, title: &str, score: i64| json!({"ref": r, "title": title, "score": score});
        let best = suggest_next_task(&client, PROJECT, &SuggestOptions::default()).await?;
        assert_eq!(best["suggestion"]["id"], CHILD, "{best}");
        assert_eq!(best["suggestion"]["ref"], "#2");
        assert_eq!(best["score"], 355);
        assert_eq!(
            best["reason"],
            "Selected because: high priority, actionable leaf task"
        );
        assert_eq!(
            best["alternatives"],
            json!([
                alt("#1", "fox trail", 220),
                alt("#5", "waiting prerequisite", 135)
            ]),
        );
        let flat = SuggestOptions {
            prefer_subtasks: false,
            ..SuggestOptions::default()
        };
        let best = suggest_next_task(&client, PROJECT, &flat).await?;
        assert_eq!(best["score"], 330);

        // Parent scope and its reference error (task_readiness.py:244-264).
        let scoped = SuggestOptions {
            parent_task_id: Some("#1"),
            ..SuggestOptions::default()
        };
        let best = suggest_next_task(&client, PROJECT, &scoped).await?;
        assert_eq!(best["suggestion"]["id"], CHILD, "{best}");
        assert_eq!(best["alternatives"], json!([]));
        let mut bad = recorded(include_str!(
            "../../../tests/contracts/v3/tasks_mcp_suggest_next_task_bad_filter.json"
        ));
        bad.as_object_mut().map(|map| map.remove("success"));
        let missing = SuggestOptions {
            parent_task_id: Some("#9090"),
            ..SuggestOptions::default()
        };
        assert_eq!(suggest_next_task(&client, PROJECT, &missing).await?, bad);

        // A batch skips a task whose files collide and caps nothing below 10 refs
        // (task_readiness.py:651-696).
        for task in [CHILD, ROOT] {
            client
                .execute(
                    "INSERT INTO task_affected_files (task_id, file_path, annotation_source)
                     VALUES ($1::text::uuid, 'src/shared.rs', 'manual')",
                    &[&task],
                )
                .await?;
        }
        let batch = SuggestOptions {
            count: 2,
            ..SuggestOptions::default()
        };
        let mut result = suggest_next_task(&client, PROJECT, &batch).await?;
        let refs: Vec<Value> = result["suggestions"]
            .as_array()
            .map(|rows| rows.iter().map(|row| row["ref"].clone()).collect())
            .unwrap_or_default();
        assert_eq!(refs, [json!("#2"), json!("#5")], "{result}");
        result.as_object_mut().map(|map| map.remove("suggestions"));
        assert_eq!(
            result,
            json!({"total_ready": 3, "count": 2, "conflicts_avoided": 1, "skipped_refs": ["#1"]}),
        );

        // Claimed work is excluded and its branch earns proximity (task_readiness.py:166-202,
        // 290-320).
        client
            .execute(
                "UPDATE tasks SET claimed_by_session_id = $2::text::uuid WHERE id = $1::text::uuid",
                &[&CHILD, &SESSION],
            )
            .await?;
        let best = suggest_next_task(&client, PROJECT, &SuggestOptions::default()).await?;
        assert_eq!(best["suggestion"]["id"], ROOT, "{best}");
        assert_eq!(best["score"], 270);
        assert_eq!(
            best["reason"],
            "Selected because: same branch as current work"
        );
        assert_eq!(
            best["alternatives"],
            json!([alt("#5", "waiting prerequisite", 135)])
        );
        let scoped = suggest_next_task(
            &client,
            PROJECT,
            &SuggestOptions {
                parent_task_id: Some("#1"),
                ..SuggestOptions::default()
            },
        )
        .await?;
        assert_eq!(scoped["suggestion"], Value::Null, "{scoped}");

        // Recommended skills are exactly the installed, enabled, undeleted always-apply
        // skills visible to the project, in name order; a project row shadows a global one
        // (skill_manager.py recommend_skills, ParsedSkill.is_always_apply).
        for (name, metadata, enabled, deleted, project) in [
            ("syn-b", r#"{"alwaysApply": true}"#, true, false, None),
            (
                "syn-a",
                r#"{"skillport": {"alwaysApply": true}}"#,
                true,
                false,
                None,
            ),
            ("syn-c", r#"{"alwaysApply": false}"#, true, false, None),
            ("syn-d", r#"{"alwaysApply": true}"#, false, false, None),
            ("syn-e", r#"{"alwaysApply": true}"#, true, true, None),
            (
                "syn-f",
                r#"{"alwaysApply": true}"#,
                true,
                false,
                Some(case_project),
            ),
            ("syn-g", r#"{"alwaysApply": true}"#, true, false, None),
            (
                "syn-g",
                r#"{"alwaysApply": false}"#,
                true,
                false,
                Some(PROJECT),
            ),
        ] {
            client
                .execute(
                    "INSERT INTO skills (id, name, description, content, metadata, source_type,
                         enabled, always_apply, injection_format, project_id, source, deleted_at)
                     VALUES (gen_random_uuid(), $1, 'Synthetic skill.', '# Synthetic',
                         $2::text::jsonb, 'local', $3, false, 'summary', $4::text::uuid,
                         'installed', CASE WHEN $5 THEN now() END)",
                    &[&name, &metadata, &enabled, &project, &deleted],
                )
                .await?;
        }
        let best = suggest_next_task(&client, PROJECT, &SuggestOptions::default()).await?;
        assert_eq!(
            best["recommended_skills"],
            json!(["syn-a", "syn-b"]),
            "{best}"
        );
        Ok(())
    })
}

/// With no project, Python's suggestion reads ready and claimed work of every project and
/// only the global skills (`task_readiness.py:205-328`, `storage/skills/_metadata.py:685`).
#[test]
fn suggestion_without_a_project_matches_python() -> Result<()> {
    with_database(async |client| {
        seed_machines(&client).await?;
        for (name, project) in [("syn-global", None), ("syn-project", Some(PROJECT))] {
            client
                .execute(
                    "INSERT INTO skills (id, name, description, content, metadata, source_type,
                         enabled, always_apply, injection_format, project_id, source)
                     VALUES (gen_random_uuid(), $1, 'Synthetic skill.', '# Synthetic',
                         '{\"alwaysApply\": true}'::jsonb, 'local', true, false, 'summary',
                         $2::text::uuid, 'installed')",
                    &[&name, &project],
                )
                .await?;
        }
        let best = suggest_next_task(&client, None, &SuggestOptions::default()).await?;
        assert_eq!(best["suggestion"]["id"], FOREIGN, "{best}");
        assert_eq!(best["score"], 355);
        assert_eq!(
            best["alternatives"],
            json!([
                {"ref": "#2", "title": "child", "score": 355},
                {"ref": "#1", "title": "fox trail", "score": 220},
                {"ref": "#5", "title": "waiting prerequisite", "score": 135},
            ]),
        );
        assert_eq!(best["recommended_skills"], json!(["syn-global"]), "{best}");

        // A sequence number needs a project to be looked up in.
        let numbered = SuggestOptions {
            parent_task_id: Some("#1"),
            ..SuggestOptions::default()
        };
        assert_eq!(
            suggest_next_task(&client, None, &numbered).await?,
            json!({
                "error": "Invalid parent_task_id: Task #1 requires project_id for seq_num lookup",
                "suggestion": null,
            }),
        );

        // Claimed work of another project occupies its files.
        client
            .execute(
                "UPDATE tasks SET claimed_by_session_id = $2::text::uuid WHERE id = $1::text::uuid",
                &[&FOREIGN, &SESSION],
            )
            .await?;
        for task in [FOREIGN, CHILD] {
            client
                .execute(
                    "INSERT INTO task_affected_files (task_id, file_path, annotation_source)
                     VALUES ($1::text::uuid, 'src/shared.rs', 'manual')",
                    &[&task],
                )
                .await?;
        }
        let batch = SuggestOptions {
            count: 2,
            ..SuggestOptions::default()
        };
        let mut result = suggest_next_task(&client, None, &batch).await?;
        let refs: Vec<Value> = result["suggestions"]
            .as_array()
            .map(|rows| rows.iter().map(|row| row["ref"].clone()).collect())
            .unwrap_or_default();
        assert_eq!(refs, [json!("#1"), json!("#5")], "{result}");
        result.as_object_mut().map(|map| map.remove("suggestions"));
        assert_eq!(
            result,
            json!({"total_ready": 3, "count": 2, "conflicts_avoided": 1, "skipped_refs": ["#2"]}),
        );
        Ok(())
    })
}

/// An empty task type filters no listing, but it is no parent's type
/// (`task_readiness.py:255-264`), so a parent with no ready descendant is not suggested.
#[test]
fn an_empty_type_never_suggests_the_parent_itself() -> Result<()> {
    with_database(async |client| {
        for (task_type, suggested) in [(None, json!(BLOCKER)), (Some(""), Value::Null)] {
            let options = SuggestOptions {
                task_type,
                parent_task_id: Some(BLOCKER),
                ..SuggestOptions::default()
            };
            let result = suggest_next_task(&client, PROJECT, &options).await?;
            assert_eq!(
                result["suggestion"]["id"], suggested,
                "{task_type:?}: {result}"
            );
        }
        Ok(())
    })
}
