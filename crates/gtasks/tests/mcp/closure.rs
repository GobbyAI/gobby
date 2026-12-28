use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::ensure;
use gobby_core::family::{FramePublisher, PublishRefused};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_tasks::admission::{AdmissionPolicy, Declaration, Evidence, PolicyError};
use gobby_tasks::close::envelope::{
    CloseEnvelope, ForeignClosePaths, prepare_close_envelope_with_ownership,
};
use gobby_tasks::closure::{
    ClosureDecision, ClosureEvaluationError, ClosureEvaluator, ClosureSnapshot,
};
use gobby_tasks::mcp::{CloseCandidateServices, close_candidate_fragments};
use sha2::{Digest, Sha256};

use super::commit_links::UNREACHABLE;
use super::update::armed_update_registry;
use super::*;

/// Collects this family's log events on the thread it is the default for.
#[derive(Clone, Default)]
struct TaskLog(Arc<Mutex<String>>);

impl TaskLog {
    fn text(&self) -> String {
        self.0.lock().expect("log").clone()
    }
}

impl tracing::Subscriber for TaskLog {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target() == "gobby.tasks"
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        event.record(
            &mut |field: &tracing::field::Field, value: &dyn std::fmt::Debug| {
                let mut log = self.0.lock().expect("log");
                log.push_str(&format!("{field}={value:?}\n"));
            },
        );
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// The pool error names the hub's endpoint, so the log keeps a fixed text only.
#[test]
fn an_unreachable_store_is_logged_without_its_error() -> Result<()> {
    let log = TaskLog::default();
    let registry = registry(candidate_fragments(pool(UNREACHABLE)?))?;
    tracing::subscriber::with_default(log.clone(), || -> Result<()> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let request = json!({
                    "task_id": LINK_TASK, "review_id": LINK_TASK,
                    "expected_closed_commit_sha": "0", "reason": "Synthetic repair of a closed candidate"
                });
                let failed =
                    call_close_tool(&registry, "repair_closed_candidate", LINK_CALLER, request)
                        .await
                        .expect_err("the store is unreachable")
                        .to_string();
                assert!(
                    failed.contains("Task storage is temporarily unavailable."),
                    "{failed}"
                );
                Ok(())
            })
    })?;
    assert_eq!(log.text(), "message=task tool storage failed\n");
    Ok(())
}

#[test]
fn a_failed_close_write_is_logged_without_its_error() -> Result<()> {
    let log = TaskLog::default();
    tracing::subscriber::with_default(log.clone(), || {
        with_database_url(async |url, client| {
            let registry = close_effects_registry(&client, &url).await?;
            client
                .batch_execute(
                    "CREATE FUNCTION fixture_refuse_close() RETURNS trigger LANGUAGE plpgsql AS $$
                     BEGIN RAISE EXCEPTION 'fixture close write refused'; END; $$;
                     CREATE TRIGGER fixture_refuse_close BEFORE UPDATE ON tasks
                     FOR EACH ROW EXECUTE FUNCTION fixture_refuse_close();",
                )
                .await?;
            let request = json!({"task_id": LINK_TASK});
            let refused = call_close_tool(&registry, "close_task", LINK_CALLER, request)
                .await?
                .to_string();
            assert!(
                refused.contains("Task storage is temporarily unavailable."),
                "{refused}"
            );
            assert_eq!(log.text(), "message=close storage failed\n");
            Ok(())
        })
    })
}

#[test]
fn failed_close_effects_are_logged_without_their_errors() -> Result<()> {
    let log = TaskLog::default();
    tracing::subscriber::with_default(log.clone(), || {
        with_database_url(async |url, client| {
            let registry = close_effects_registry(&client, &url).await?;
            client
                .batch_execute(
                    "UPDATE tasks SET category = 'manual';
                     CREATE FUNCTION fixture_refuse_effect() RETURNS trigger LANGUAGE plpgsql AS $$
                     BEGIN RAISE EXCEPTION 'fixture close effect refused'; END; $$;
                     CREATE TRIGGER fixture_refuse_effect BEFORE INSERT OR UPDATE ON session_tasks
                     FOR EACH ROW EXECUTE FUNCTION fixture_refuse_effect();
                     CREATE TRIGGER fixture_refuse_effect BEFORE INSERT OR UPDATE ON session_variables
                     FOR EACH ROW EXECUTE FUNCTION fixture_refuse_effect();",
                )
                .await?;
            let request = json!({"task_id": LINK_TASK, "changes_summary": "Verified the setup."});
            let response = call_close_tool(&registry, "close_task", LINK_CALLER, request).await?;
            assert_eq!(response["closed"], true, "{response}");
            let expected: String = [
                "could not link closing session",
                "could not queue close memory review",
                "could not clean finished claim",
            ]
            .map(|message| format!("message={message}\ntask={LINK_TASK}\n"))
            .concat();
            assert_eq!(log.text(), expected);
            Ok(())
        })
    })
}

struct FixtureEvaluator;

impl ClosureEvaluator for FixtureEvaluator {
    fn evaluate<'a>(
        &'a self,
        snapshot: &'a ClosureSnapshot,
        _agent: &'a Value,
        _rules: &'a [Value],
    ) -> BoxFut<'a, Result<ClosureDecision, ClosureEvaluationError>> {
        Box::pin(async move {
            let revision = Sha256::digest(serde_json::to_vec(snapshot).expect("fixture snapshot"));
            Ok(ClosureDecision {
                allowed: true,
                blockers: Vec::new(),
                policy_revision: "fixture-policy".into(),
                snapshot_revision: revision.iter().map(|byte| format!("{byte:02x}")).collect(),
            })
        })
    }
}

struct FixtureAdmission;

impl AdmissionPolicy for FixtureAdmission {
    fn definition_capabilities(&self, definition: &Value) -> Option<Vec<String>> {
        serde_json::from_value(definition.get("capabilities")?.clone()).ok()
    }

    fn authorship(
        &self,
        _definition: &Value,
        _rules: &[Value],
    ) -> Result<(bool, Vec<Declaration>), PolicyError> {
        Ok((false, Vec::new()))
    }

    fn evidence_grant(
        &self,
        definition: &Value,
        _kind: &str,
        _result: &str,
    ) -> Result<Value, String> {
        if definition["task_attestation_writes"] == json!(["*"]) {
            return Ok(json!({}));
        }
        Err("fixture definition has no evidence grant".into())
    }

    fn shape_refusal(
        &self,
        _definition: &Value,
        _rules: &[Value],
        _task: &Value,
        _evidence: &Evidence<'_>,
    ) -> Option<String> {
        None
    }
}

fn candidate_services() -> CloseCandidateServices {
    CloseCandidateServices {
        machine: MACHINE.parse().expect("fixture machine"),
        evaluator: Arc::new(FixtureEvaluator),
        ownership: Arc::new(ForeignPathsFixture),
        admission: Arc::new(FixtureAdmission),
        publisher: None,
    }
}

fn candidate_fragments(pool: Arc<Pool>) -> Vec<Fragment> {
    close_candidate_fragments(pool, candidate_services())
}

async fn call_close_tool(
    registry: &ToolRegistry,
    name: &str,
    caller: &str,
    args: Value,
) -> Result<Value> {
    let context = ToolContext {
        session_id: Some(caller.into()),
        project_id: Some(LINK_PROJECT.into()),
        machine_id: Some(MACHINE.into()),
        caller: Some(ToolCaller::Session {
            session_id: caller.into(),
            project_id: LINK_PROJECT.into(),
            user_id: None,
        }),
        ..Default::default()
    };
    Ok(registry.call(TASKS, name, context, args).await?)
}

#[test]
fn close_descriptors_are_dormant_and_match_python() -> Result<()> {
    with_database_url(async |url, _client| {
        let pool = pool(&url)?;
        let mut production = read_fragments(Arc::clone(&pool));
        production.extend(write_fragments(Arc::clone(&pool)));
        let active = registry(production)?;
        let candidate = registry(candidate_fragments(pool))?;
        let names = [
            "close_task",
            "repair_closed_candidate",
            "record_attestation",
        ];
        assert_eq!(super::names(&candidate, TASKS), names);
        let listing = recorded_listing(TASKS);
        for (name, recording) in names.into_iter().zip([
            include_str!("../../../../tests/contracts/v3/tasks_mcp_schema_close_task.json"),
            include_str!(
                "../../../../tests/contracts/v3/tasks_mcp_schema_repair_closed_candidate.json"
            ),
            include_str!("../../../../tests/contracts/v3/tasks_mcp_schema_record_attestation.json"),
        ]) {
            assert!(active.tool(TASKS, name).is_none());
            let definition = candidate.tool(TASKS, name).expect(name);
            let expected = &structured(recording)["tool"];
            assert_eq!(definition.description(), expected["description"]);
            assert_eq!(definition.input_schema(), &expected["inputSchema"]);
            assert!(!definition.read_only());
            let listed = listing
                .iter()
                .find(|entry| entry["name"] == name)
                .expect(name);
            assert_eq!(
                definition.brief().map(Value::from),
                Some(listed["brief"].clone())
            );
        }
        Ok(())
    })
}

#[test]
fn record_attestation_requires_a_writer_and_appends_one_correction() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        seed_link_claim_grant(&client).await?;
        client
            .execute(
                "UPDATE sessions SET agent_depth = 1 WHERE id = $1::text::uuid",
                &[&LINK_OWNER],
            )
            .await?;
        client
            .execute(
                "UPDATE agent_definitions SET definition_json = definition_json || $1::jsonb
             WHERE name = 'claim-link-fixture'",
                &[&json!({"task_attestation_writes": ["*"]})],
            )
            .await?;
        let registry = registry(candidate_fragments(pool(&url)?))?;
        let submission = json!({
            "task_id": LINK_TASK, "kind": "fixture-proof", "result": "verified",
            "summary": "First proof", "idempotency_key": "fixture-first-proof"
        });
        let tool = "record_attestation";
        let denied = call_close_tool(&registry, tool, LINK_OWNER, submission.clone()).await?;
        assert_eq!(
            denied["error"],
            "attestation author requires an enabled installed definition"
        );
        let first = call_close_tool(&registry, tool, LINK_CALLER, submission.clone()).await?;
        assert_eq!(first["created"], true, "{first}");
        assert_eq!(first["record"]["sequence"], 1);
        let replay = call_close_tool(&registry, tool, LINK_CALLER, submission).await?;
        assert_eq!(replay["created"], false);
        assert_eq!(replay["record"], first["record"]);
        let correction = json!({
            "task_id": LINK_TASK, "kind": "fixture-proof", "result": "verified",
            "summary": "Corrected proof", "supersedes_id": first["record"]["id"]
        });
        let corrected = call_close_tool(&registry, tool, LINK_CALLER, correction.clone()).await?;
        assert_eq!(corrected["record"]["sequence"], 2, "{corrected}");
        assert_eq!(corrected["record"]["supersedes_id"], first["record"]["id"]);
        let repeated = call_close_tool(&registry, tool, LINK_CALLER, correction).await?;
        assert_eq!(repeated["error"], "attestation was already superseded");
        Ok(())
    })
}

#[test]
fn closing_session_is_linked_once() -> Result<()> {
    with_database_url(async |url, client| {
        let registry = close_effects_registry(&client, &url).await?;
        for _ in 0..2 {
            let closed = call_close_tool(
                &registry,
                "close_task",
                LINK_CALLER,
                json!({"task_id": LINK_TASK}),
            )
            .await?;
            assert_eq!(closed["closed"], true, "{closed}");
        }
        let links: Vec<String> = client
            .query(
                "SELECT session_id::text FROM session_tasks
                 WHERE task_id = $1::text::uuid AND action = 'closed'",
                &[&LINK_TASK],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        assert_eq!(links, [LINK_CALLER]);
        Ok(())
    })
}

#[test]
fn close_queues_review_on_the_pre_close_owner_lineage() -> Result<()> {
    with_database_url(async |url, client| {
        let registry = close_effects_registry(&client, &url).await?;
        let interactive_parent = "d5000000-0000-4000-8000-000000000006";
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)
                 VALUES ($1::text::uuid, $1, $2::text::uuid, 'codex', $3::text::uuid, 'active', 3)",
                &[&interactive_parent, &MACHINE, &LINK_PROJECT],
            )
            .await?;
        client
            .execute(
                "UPDATE sessions SET parent_session_id = $2::text::uuid, agent_depth = 1
                 WHERE id = $1::text::uuid",
                &[&LINK_OWNER, &interactive_parent],
            )
            .await?;
        client
            .execute(
                "UPDATE tasks SET category = 'manual' WHERE id = $1::text::uuid",
                &[&LINK_TASK],
            )
            .await?;
        let response = call_close_tool(
            &registry,
            "close_task",
            LINK_CALLER,
            json!({"task_id": LINK_TASK, "changes_summary": "  Verify the completed setup.  "}),
        )
        .await?;
        assert_eq!(response["closed"], true, "{response}");
        let pending: Value = client
            .query_one(
                "SELECT COALESCE((SELECT variables->'_memory_pending_task_reviews'
                   FROM session_variables WHERE session_id = $1::text::uuid), '[]'::jsonb)",
                &[&interactive_parent],
            )
            .await?
            .get(0);
        assert_eq!(pending.as_array().map(Vec::len), Some(1), "{pending}");
        assert_eq!(pending[0]["task_id"], LINK_TASK);
        assert_eq!(pending[0]["task_ref"], "#1");
        assert_eq!(pending[0]["changes_summary"], "Verify the completed setup.");
        let other_targets: i64 = client
            .query_one(
                "SELECT count(*) FROM session_variables WHERE session_id <> $1::text::uuid
                   AND variables->'_memory_pending_task_reviews' @> $2::jsonb",
                &[&interactive_parent, &json!([{"task_id": LINK_TASK}])],
            )
            .await?
            .get(0);
        assert_eq!(other_targets, 0);
        Ok(())
    })
}

#[test]
fn close_cleans_only_the_former_owners_finished_claim() -> Result<()> {
    with_database_url(async |url, client| {
        let registry = close_effects_registry(&client, &url).await?;
        let variables = json!({
            "task_claimed": true,
            "active_task_id": LINK_TASK,
            "claimed_tasks": {(LINK_TASK): {}, (LINK_OTHER_TASK): {}},
            "task_edited_files": {(LINK_TASK): ["old.rs"], (LINK_OTHER_TASK): ["keep.rs"]},
            "task_edited_file_checkouts": {(LINK_TASK): {}, (LINK_OTHER_TASK): {}},
            "task_edited_file_times": {(LINK_TASK): {}, (LINK_OTHER_TASK): {}},
            "task_live_edit_starts": {(LINK_TASK): {}, (LINK_OTHER_TASK): {}},
            "task_edited_checkout_times": {(LINK_TASK): {"history": 1}},
            "task_edited_checkout_hashes": {(LINK_TASK): {"history": "fixture"}},
        });
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, $2)",
                &[&LINK_OWNER, &variables],
            )
            .await?;
        let response = call_close_tool(
            &registry,
            "close_task",
            LINK_CALLER,
            json!({"task_id": LINK_TASK}),
        )
        .await?;
        assert_eq!(response["closed"], true, "{response}");
        let after: Value = client
            .query_one(
                "SELECT variables FROM session_variables WHERE session_id = $1::text::uuid",
                &[&LINK_OWNER],
            )
            .await?
            .get(0);
        assert_eq!(after["task_claimed"], true);
        assert_eq!(after["active_task_id"], Value::Null);
        for key in [
            "claimed_tasks",
            "task_edited_files",
            "task_edited_file_checkouts",
            "task_edited_file_times",
            "task_live_edit_starts",
        ] {
            assert!(after[key].get(LINK_TASK).is_none(), "{key}: {after}");
            assert_eq!(after[key][LINK_OTHER_TASK], variables[key][LINK_OTHER_TASK]);
        }
        for key in ["task_edited_checkout_times", "task_edited_checkout_hashes"] {
            assert_eq!(after[key], variables[key]);
        }
        Ok(())
    })
}

/// A checkout holding `plan`, registered as the active plan of the epic `LINK_TASK`, and the
/// path of its coverage file.
async fn epic_plan_checkout(client: &Client, plan: &str) -> Result<(CloseCheckout, PathBuf)> {
    let checkout = CloseCheckout::create()?;
    checkout.git(&["commit", "--allow-empty", "-m", "Fixture base"])?;
    let coverage_dir = checkout
        .0
        .join(format!(".gobby/plans/coverage/{LINK_PROJECT}/1"));
    let coverage = coverage_dir.join("fixture.coverage.yaml");
    fs::create_dir_all(checkout.0.join(".gobby/plans"))?;
    fs::write(checkout.0.join(plan), "# Fixture plan\n")?;
    fs::create_dir_all(coverage_dir)?;
    fs::write(&coverage, "fixture: true\n")?;
    client
        .execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path)
             VALUES ($1::text::uuid, $2::text::uuid, $3)",
            &[
                &MACHINE,
                &LINK_PROJECT,
                &checkout.0.to_str().expect("fixture path"),
            ],
        )
        .await?;
    client
        .execute(
            "UPDATE tasks SET task_type = 'epic' WHERE id = $1::text::uuid",
            &[&LINK_TASK],
        )
        .await?;
    client
        .execute(
            "INSERT INTO plans (id, project_id, plan_id, plan_path, plan_kind, state, root_task_ref)
             VALUES (gen_random_uuid(), $1::text::uuid, 'fixture', $2, 'implementation', 'active', '#1')",
            &[&LINK_PROJECT, &plan],
        )
        .await?;
    Ok((checkout, coverage))
}

#[test]
fn failed_plan_archives_are_logged_without_their_errors() -> Result<()> {
    for (archived, message) in [
        (false, "could not archive terminal plan"),
        (true, "could not remove archived plan coverage"),
    ] {
        let log = TaskLog::default();
        tracing::subscriber::with_default(log.clone(), || {
            with_database_url(async |url, client| {
                let registry = close_effects_registry(&client, &url).await?;
                let plan = ".gobby/plans/fixture.md";
                let (checkout, coverage) = epic_plan_checkout(&client, plan).await?;
                if archived {
                    // A directory in the coverage file's place cannot be unlinked.
                    fs::remove_file(&coverage)?;
                    fs::create_dir(&coverage)?;
                } else {
                    client
                        .batch_execute(
                            "CREATE FUNCTION fixture_refuse_archive() RETURNS trigger
                             LANGUAGE plpgsql AS $$
                             BEGIN RAISE EXCEPTION 'fixture archive refused'; END; $$;
                             CREATE TRIGGER fixture_refuse_archive BEFORE UPDATE ON plans
                             FOR EACH ROW EXECUTE FUNCTION fixture_refuse_archive();",
                        )
                        .await?;
                }
                let request = json!({"task_id": LINK_TASK});
                let response =
                    call_close_tool(&registry, "close_task", LINK_CALLER, request).await?;
                assert_eq!(response["closed"], true, "{response}");
                assert_eq!(checkout.0.join(plan).exists(), !archived);
                assert_eq!(log.text(), format!("message={message}\ntask={LINK_TASK}\n"));
                Ok(())
            })
        })?;
    }
    Ok(())
}

#[test]
fn terminal_epic_archives_its_plan_once() -> Result<()> {
    with_database_url(async |url, client| {
        let registry = close_effects_registry(&client, &url).await?;
        let plan = ".gobby/plans/fixture.md";
        let completed = ".gobby/plans/completed/fixture.md";
        let (checkout, coverage) = epic_plan_checkout(&client, plan).await?;
        let preview = call_close_tool(
            &registry,
            "close_task",
            LINK_CALLER,
            json!({"task_id": LINK_TASK, "preview": true}),
        )
        .await?;
        assert_eq!(preview["can_close"], true, "{preview}");
        assert!(checkout.0.join(plan).is_file());
        assert!(coverage.is_file());
        assert!(!checkout.0.join(completed).exists());
        for _ in 0..2 {
            let response = call_close_tool(
                &registry,
                "close_task",
                LINK_CALLER,
                json!({"task_id": LINK_TASK}),
            )
            .await?;
            assert_eq!(response["closed"], true, "{response}");
        }
        let row = client
            .query_one(
                "SELECT state, plan_path, archived_at IS NOT NULL FROM plans
                 WHERE project_id = $1::text::uuid AND plan_id = 'fixture'",
                &[&LINK_PROJECT],
            )
            .await?;
        assert_eq!(row.get::<_, String>(0), "archived");
        assert_eq!(row.get::<_, String>(1), completed);
        assert!(row.get::<_, bool>(2));
        assert!(!checkout.0.join(plan).exists());
        assert!(!coverage.exists());
        assert_eq!(
            fs::read_to_string(checkout.0.join(completed))?,
            "# Fixture plan\n"
        );
        Ok(())
    })
}

#[test]
fn closing_the_last_child_archives_its_ancestor_epics_plan() -> Result<()> {
    database_url_for_tests()?;
    with_database_url(async |url, client| {
        let registry = close_effects_registry(&client, &url).await?;
        let (checkout, coverage) = last_child_of_an_epic(&client).await?;
        let request = json!({"task_id": LINK_OTHER_TASK});
        let response = call_close_tool(&registry, "close_task", LINK_CALLER, request).await?;
        assert_eq!(response["closed"], true, "{response}");
        assert_epic_plan_archived(&client, &coverage).await?;
        assert!(!checkout.0.join(EPIC_PLAN).exists());
        assert!(checkout.0.join(COMPLETED_EPIC_PLAN).is_file());
        Ok(())
    })
}

const EPIC_PLAN: &str = ".gobby/plans/fixture.md";
const COMPLETED_EPIC_PLAN: &str = ".gobby/plans/completed/fixture.md";

/// [`epic_plan_checkout`] with the other task as the epic's only child.
async fn last_child_of_an_epic(client: &Client) -> Result<(CloseCheckout, PathBuf)> {
    let fixture = epic_plan_checkout(client, EPIC_PLAN).await?;
    client
        .execute(
            "UPDATE tasks SET parent_task_id = $1::text::uuid WHERE id = $2::text::uuid",
            &[&LINK_TASK, &LINK_OTHER_TASK],
        )
        .await?;
    Ok(fixture)
}

/// The epic is closed, its plan row archived under `completed/` and its coverage removed.
async fn assert_epic_plan_archived(client: &Client, coverage: &Path) -> Result<()> {
    let row = client
        .query_one(
            "SELECT t.closed_at IS NOT NULL, plan.state, plan.plan_path,
                    plan.archived_at IS NOT NULL
             FROM tasks t JOIN plans plan ON plan.project_id = t.project_id
             WHERE t.id = $1::text::uuid AND plan.plan_id = 'fixture'",
            &[&LINK_TASK],
        )
        .await?;
    assert!(row.get::<_, bool>(0), "the epic stayed open");
    assert_eq!(row.get::<_, String>(1), "archived");
    assert_eq!(row.get::<_, String>(2), COMPLETED_EPIC_PLAN);
    assert!(row.get::<_, bool>(3), "the archive has no time");
    assert!(!coverage.exists(), "the coverage manifest stayed");
    Ok(())
}

/// The epic is closed and its plan row, path and coverage are as they were.
async fn assert_epic_plan_untouched(client: &Client, coverage: &Path) -> Result<()> {
    let row = client
        .query_one(
            "SELECT t.closed_at IS NOT NULL, plan.state, plan.plan_path,
                    plan.archived_at IS NULL
             FROM tasks t JOIN plans plan ON plan.project_id = t.project_id
             WHERE t.id = $1::text::uuid AND plan.plan_id = 'fixture'",
            &[&LINK_TASK],
        )
        .await?;
    assert!(row.get::<_, bool>(0), "the epic stayed open");
    assert_eq!(row.get::<_, String>(1), "active");
    assert_eq!(row.get::<_, String>(2), EPIC_PLAN);
    assert!(row.get::<_, bool>(3), "the plan has an archive time");
    assert!(coverage.is_file(), "the coverage manifest was removed");
    Ok(())
}

/// Python leaves the plan of a closed epic as it is when the plan file is missing:
/// `storage/plans.py:301-303` calls `_relative_plan_path`, which raises at `:396-400` before any
/// change, and `hooks/event_handlers/_plan.py:26-33` catches it.
#[test]
fn a_named_epics_plan_without_its_file_is_left_as_it_is() -> Result<()> {
    database_url_for_tests()?;
    with_database_url(async |url, client| {
        let registry = close_effects_registry(&client, &url).await?;
        let (checkout, coverage) = epic_plan_checkout(&client, EPIC_PLAN).await?;
        fs::remove_file(checkout.0.join(EPIC_PLAN))?;
        let request = json!({"task_id": LINK_TASK});
        let response = call_close_tool(&registry, "close_task", LINK_CALLER, request).await?;
        assert_eq!(response["closed"], true, "{response}");
        assert_epic_plan_untouched(&client, &coverage).await?;
        assert!(!checkout.0.join(EPIC_PLAN).exists());
        assert!(!checkout.0.join(COMPLETED_EPIC_PLAN).exists());
        Ok(())
    })
}

/// Here the file was moved to `completed/` before the close; it stays there, unchanged.
#[test]
fn an_ancestor_epics_plan_whose_file_was_moved_is_left_as_it_is() -> Result<()> {
    database_url_for_tests()?;
    with_database_url(async |url, client| {
        let registry = close_effects_registry(&client, &url).await?;
        let (checkout, coverage) = last_child_of_an_epic(&client).await?;
        let completed = checkout.0.join(COMPLETED_EPIC_PLAN);
        fs::create_dir_all(checkout.0.join(".gobby/plans/completed"))?;
        fs::rename(checkout.0.join(EPIC_PLAN), &completed)?;
        let request = json!({"task_id": LINK_OTHER_TASK});
        let response = call_close_tool(&registry, "close_task", LINK_CALLER, request).await?;
        assert_eq!(response["closed"], true, "{response}");
        assert_epic_plan_untouched(&client, &coverage).await?;
        assert!(!checkout.0.join(EPIC_PLAN).exists());
        assert_eq!(fs::read_to_string(completed)?, "# Fixture plan\n");
        Ok(())
    })
}

/// Python archives the plan of each epic the delete or reparent of its last open child closes
/// (`storage/tasks/_close.py::close_eligible_parent_chain`).
#[test]
fn deleting_the_last_child_archives_its_ancestor_epics_plan() -> Result<()> {
    database_url_for_tests()?;
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        let registry = armed_delete_registry(&client, &url, &Vacated::new(true)).await?;
        let (checkout, coverage) = last_child_of_an_epic(&client).await?;
        let answer = registry
            .call(
                TASKS,
                "delete_task",
                session_context(LINK_OWNER, LINK_PROJECT),
                json!({"task_id": "#2"}),
            )
            .await?;
        assert_eq!(
            answer,
            json!({"ref": "#2", "deleted_task_id": LINK_OTHER_TASK})
        );
        assert_epic_plan_archived(&client, &coverage).await?;
        assert!(!checkout.0.join(EPIC_PLAN).exists());
        assert!(checkout.0.join(COMPLETED_EPIC_PLAN).is_file());
        Ok(())
    })
}

#[test]
fn reparenting_the_last_child_archives_its_ancestor_epics_plan() -> Result<()> {
    database_url_for_tests()?;
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        let registry = armed_update_registry(&client, &url, &Vacated::new(true)).await?;
        let (checkout, coverage) = last_child_of_an_epic(&client).await?;
        let answer = registry
            .call(
                TASKS,
                "update_task",
                session_context(LINK_OWNER, LINK_PROJECT),
                json!({"task_id": "#2", "parent_task_id": ""}),
            )
            .await?;
        assert_eq!(answer, json!({}));
        assert_epic_plan_archived(&client, &coverage).await?;
        assert!(!checkout.0.join(EPIC_PLAN).exists());
        assert!(checkout.0.join(COMPLETED_EPIC_PLAN).is_file());
        Ok(())
    })
}

#[test]
fn preview_and_stale_close_leave_no_post_close_effects() -> Result<()> {
    with_database_url(async |url, client| {
        let registry = close_effects_registry(&client, &url).await?;
        client
            .execute(
                "UPDATE tasks SET category = 'manual' WHERE id = $1::text::uuid",
                &[&LINK_TASK],
            )
            .await?;
        let preview = call_close_tool(
            &registry,
            "close_task",
            LINK_CALLER,
            json!({"task_id": LINK_TASK, "preview": true, "changes_summary": "Verified the setup."}),
        )
        .await?;
        assert_eq!(preview["can_close"], true, "{preview}");
        let refused = call_close_tool(
            &registry,
            "close_task",
            LINK_CALLER,
            json!({"task_id": LINK_TASK, "expected_closure_revision": "stale-fixture", "changes_summary": "Verified the setup."}),
        )
        .await?;
        assert_eq!(refused["error"], "close_state_changed", "{refused}");
        let row = client
            .query_one(
                "SELECT closed_at IS NULL, claimed_by_session_id::text,
                        NOT EXISTS (SELECT 1 FROM session_tasks WHERE task_id = tasks.id)
                 FROM tasks WHERE id = $1::text::uuid",
                &[&LINK_TASK],
            )
            .await?;
        assert!(row.get::<_, bool>(0));
        assert_eq!(row.get::<_, String>(1), LINK_OWNER);
        assert!(row.get::<_, bool>(2));
        let pending: bool = client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM session_variables
                 WHERE session_id = $1::text::uuid
                   AND variables->'_memory_pending_task_reviews' @> $2::jsonb)",
                &[&LINK_OWNER, &json!([{"task_id": LINK_TASK}])],
            )
            .await?
            .get(0);
        assert!(!pending);
        Ok(())
    })
}

pub(super) async fn close_effects_registry(client: &Client, url: &str) -> Result<ToolRegistry> {
    Ok(registry(candidate_fragments(
        close_effects_pool(client, url).await?,
    ))?)
}

async fn close_effects_pool(client: &Client, url: &str) -> Result<Arc<Pool>> {
    seed_guarded_links(client).await?;
    seed_link_claim_grant(client).await?;
    client
        .execute(
            "UPDATE agent_definitions SET definition_json = definition_json || $1::jsonb
             WHERE name = 'claim-link-fixture'",
            &[&json!({"respect_task_protections": false})],
        )
        .await?;
    let token = "task-mcp-close-effects-test";
    client
        .execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ($1, 1, 'fixture')",
            &[&token],
        )
        .await?;
    let pool = Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-gtasks-mcp-close-effects-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?
    .with_fence(WriteFence::new(token, 1));
    Ok(Arc::new(pool))
}

struct ReclaimOnClose {
    url: String,
    renewed: Value,
}

impl FramePublisher for ReclaimOnClose {
    fn publish_frames(&self, event: &Value, _frames: Vec<String>) -> Result<(), PublishRefused> {
        assert_eq!(event["state"], "closed");
        assert_eq!(event["task_id"], LINK_TASK);
        // The fixture's current-thread runtime is inside this synchronous callback.
        std::thread::scope(|scope| {
            scope
                .spawn(|| -> Result<()> {
                    let mut client = connect_readwrite_without_grant(&self.url)?;
                    client.batch_execute("SET statement_timeout = '5s'")?;
                    let inserted = client.execute(
                        "WITH reclaimed AS (
                        UPDATE tasks SET closed_at = NULL, closed_reason = NULL,
                            claimed_by_session_id = $2::text::uuid
                        WHERE id = $1::text::uuid AND closed_at IS NOT NULL
                        RETURNING claimed_by_session_id
                     )
                     INSERT INTO session_variables (session_id, variables)
                     SELECT claimed_by_session_id, $3 FROM reclaimed",
                        &[&LINK_TASK, &LINK_OWNER, &self.renewed],
                    )?;
                    ensure!(inserted == 1, "expected the first close to have committed");
                    Ok(())
                })
                .join()
                .expect("reclaim thread")
                .expect("reclaim closed fixture task");
        });
        Ok(())
    }
}

#[test]
fn delayed_close_effects_leave_a_renewed_claim_intact() -> Result<()> {
    with_database_url(async |url, client| {
        let pool = close_effects_pool(&client, &url).await?;
        client.execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, status, prompt, task_id)
             VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, 'codex', 'running',
                     'fixture', $3::text::uuid)",
            &[&MACHINE, &LINK_OWNER, &LINK_TASK],
        ).await?;
        let renewed = json!({
            "task_claimed": true,
            "active_task_id": LINK_TASK,
            "claimed_tasks": {(LINK_TASK): {}},
            "task_edited_files": {(LINK_TASK): ["renewed.rs"]},
        });
        let services = CloseCandidateServices {
            publisher: Some(Arc::new(ReclaimOnClose {
                url,
                renewed: renewed.clone(),
            })),
            ..candidate_services()
        };
        let registry = registry(close_candidate_fragments(pool, services))?;
        let response = call_close_tool(
            &registry,
            "close_task",
            LINK_CALLER,
            json!({"task_id": LINK_TASK, "changes_summary": "Completed before reopening."}),
        )
        .await?;
        assert_eq!(response["closed"], true, "{response}");
        let row = client
            .query_one(
                "SELECT t.closed_at IS NULL, t.claimed_by_session_id::text, v.variables,
                    EXISTS (SELECT 1 FROM session_tasks WHERE task_id = t.id AND action = 'closed')
             FROM tasks t JOIN session_variables v ON v.session_id = t.claimed_by_session_id
             WHERE t.id = $1::text::uuid",
                &[&LINK_TASK],
            )
            .await?;
        assert!(row.get::<_, bool>(0));
        assert_eq!(row.get::<_, String>(1), LINK_OWNER);
        assert_eq!(row.get::<_, Value>(2), renewed);
        assert!(!row.get::<_, bool>(3));
        Ok(())
    })
}

#[test]
fn close_preview_binds_the_revision_and_a_stale_write_leaves_the_task_open() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        seed_link_claim_grant(&client).await?;
        client
            .execute(
                "UPDATE tasks SET claimed_by_session_id = $1::text::uuid WHERE id = $2::text::uuid",
                &[&LINK_CALLER, &LINK_TASK],
            )
            .await?;
        client
            .execute(
                "UPDATE agent_definitions SET definition_json = definition_json || $1::jsonb
             WHERE name = 'claim-link-fixture'",
                &[&json!({"respect_task_protections": false})],
            )
            .await?;
        let token = "task-mcp-close-test";
        client
            .execute(
                "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ($1, 1, 'fixture')",
                &[&token],
            )
            .await?;
        let pool = Pool::build(
            &url,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-gtasks-mcp-close-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?
        .with_fence(WriteFence::new(token, 1));
        let registry = registry(candidate_fragments(Arc::new(pool)))?;
        let preview = call_close_tool(
            &registry,
            "close_task",
            LINK_CALLER,
            json!({"task_id": "#1", "preview": true}),
        )
        .await?;
        assert_eq!(preview["preview"], true, "{preview}");
        assert_eq!(preview["can_close"], true, "{preview}");
        let revision = preview["snapshot_revision"]
            .as_str()
            .expect("close snapshot revision");
        client
            .execute(
                "UPDATE tasks SET title = 'Changed after preview', updated_at = clock_timestamp()
             WHERE id = $1::text::uuid",
                &[&LINK_TASK],
            )
            .await?;
        let stale = call_close_tool(
            &registry,
            "close_task",
            LINK_CALLER,
            json!({"task_id": LINK_TASK, "expected_closure_revision": revision}),
        )
        .await?;
        assert_eq!(stale["error"], "close_state_changed", "{stale}");
        let open: bool = client
            .query_one(
                "SELECT closed_at IS NULL FROM tasks WHERE id = $1::text::uuid",
                &[&LINK_TASK],
            )
            .await?
            .get(0);
        assert!(open);
        let fresh = call_close_tool(
            &registry,
            "close_task",
            LINK_CALLER,
            json!({"task_id": LINK_TASK, "preview": true}),
        )
        .await?;
        let close = call_close_tool(
            &registry,
            "close_task",
            LINK_CALLER,
            json!({
                "task_id": LINK_TASK, "expected_closure_revision": fresh["snapshot_revision"]
            }),
        )
        .await?;
        assert_eq!(close["closed"], true, "{close}");
        Ok(())
    })
}

struct UnexpectedEvaluation;

impl ClosureEvaluator for UnexpectedEvaluation {
    fn evaluate<'a>(
        &'a self,
        _snapshot: &'a ClosureSnapshot,
        _agent: &'a Value,
        _rules: &'a [Value],
    ) -> BoxFut<'a, Result<ClosureDecision, ClosureEvaluationError>> {
        panic!("scope refusal reached the closure evaluator")
    }
}

#[test]
fn close_scope_refuses_another_claim_before_policy_evaluation() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        seed_link_claim_grant(&client).await?;
        client
            .execute(
                "UPDATE agent_definitions SET definition_json = definition_json || $1::jsonb
             WHERE name = 'claim-link-fixture'",
                &[&json!({"task_close_scope": {"own_claim_only": true}})],
            )
            .await?;
        let registry = registry(close_candidate_fragments(
            pool(&url)?,
            CloseCandidateServices {
                evaluator: Arc::new(UnexpectedEvaluation),
                ..candidate_services()
            },
        ))?;
        for preview in [true, false] {
            let result = call_close_tool(
                &registry,
                "close_task",
                LINK_CALLER,
                json!({"task_id": LINK_TASK, "preview": preview}),
            )
            .await?;
            assert_eq!(result["error"], "task_close_scope_forbidden", "{result}");
            assert_eq!(
                result["message"],
                "The definition's task scope requires the caller's own claim."
            );
            assert_eq!(result["closed"], false);
        }
        Ok(())
    })
}

struct CloseCheckout(PathBuf);

impl CloseCheckout {
    fn create() -> Result<Self> {
        let root = std::env::temp_dir().join(format!("gobby-close-mcp-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root)?;
        let mut checkout = Self(root);
        checkout.0 = checkout.0.canonicalize()?;
        checkout.git(&["init", "--initial-branch=trunk"])?;
        Ok(checkout)
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        let output = Command::new("/usr/bin/git")
            .current_dir(&self.0)
            .env_clear()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(args)
            .output()?;
        ensure!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
    }
}

impl Drop for CloseCheckout {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn repair_checks_archived_provenance_and_only_apply_changes_the_marker() -> Result<()> {
    with_database_url(async |url, client| {
        const PROJECT: &str = "c0540c27-cee3-5dc4-81a7-7d003895948f";
        const REVIEW: &str = "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b8c11";
        const TASK: &str = "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b8a11";
        let checkout = CloseCheckout::create()?;
        checkout.git(&["commit", "--allow-empty", "-m", "base"])?;
        let base = checkout.git(&["rev-parse", "HEAD"])?;
        checkout.git(&["commit", "--allow-empty", "-m", "reviewed candidate"])?;
        let candidate = checkout.git(&["rev-parse", "HEAD"])?;
        let linked = &candidate[..12];
        seed_guarded_links(&client).await?;
        let archive = include_str!("../../../../tests/contracts/v3/seeds/tasks_mcp_repair_closed_candidate_preview.sql")
            .replace(PROJECT, LINK_PROJECT)
            .replace("'active', 2, FALSE", "'active', 3, FALSE")
            .replace(
                "(SELECT machine_id FROM sessions WHERE external_id = 'tasks_mcp_repair_closed_candidate_preview/worker')",
                &format!("'{MACHINE}'"),
            )
            .replace("370f771a3f7ab6bab858639c83ba753c408b9a05", &base)
            .replace("427e27558468e475b080b5455c10a46e38c1733b", &candidate)
            .replace("427e27558468", linked)
            .replace("0, 1, '1'", "0, 3, '3'");
        client.batch_execute(&archive).await?;
        client
            .execute(
                "INSERT INTO project_checkouts (machine_id, project_id, root_path)
             VALUES ($1::text::uuid, $2::text::uuid, $3)",
                &[&MACHINE, &LINK_PROJECT, &checkout.0.to_str().unwrap()],
            )
            .await?;
        let repair_pool = pool(&url)?;
        let registry = registry(candidate_fragments(Arc::clone(&repair_pool)))?;
        let tool = "repair_closed_candidate";
        let mut args = json!({
            "task_id": TASK, "review_id": REVIEW, "expected_closed_commit_sha": base,
            "reason": "Restore the exact candidate of the archived review"
        });
        let preview = call_close_tool(&registry, tool, LINK_CALLER, args.clone()).await?;
        assert_eq!(preview["applied"], false, "{preview}");
        assert_eq!(preview["candidate_commit_sha"], candidate);
        assert_eq!(preview["commit_shas"], json!([linked]));
        let before: Value = client
            .query_one(
                "SELECT to_jsonb(t) - 'updated_at' FROM tasks t WHERE id = $1::text::uuid",
                &[&TASK],
            )
            .await?
            .get(0);
        assert_eq!(before["closed_commit_sha"], base);

        args["preview"] = json!(false);
        let mut wrong = args.clone();
        wrong["expected_closed_commit_sha"] = json!("changed marker");
        let refused = call_close_tool(&registry, tool, LINK_CALLER, wrong).await?;
        assert_eq!(refused["error"], "closed_candidate_repair_refused");
        assert_eq!(
            refused["message"],
            "The closed marker changed; inspect canonical state before retrying."
        );
        client
            .execute(
                "UPDATE task_close_review_history SET caller_session_id = $2::text::uuid
             WHERE id = $1::text::uuid",
                &[&REVIEW, &LINK_CALLER],
            )
            .await?;
        let refused = call_close_tool(&registry, tool, LINK_CALLER, args.clone()).await?;
        assert_eq!(refused["error"], "closed_candidate_repair_refused");
        assert_eq!(
            refused["message"],
            "The review does not prove this original closed state."
        );
        client.execute(
            "UPDATE task_close_review_history
             SET caller_session_id = (SELECT closed_in_session_id FROM tasks WHERE id = $2::text::uuid)
             WHERE id = $1::text::uuid",
            &[&REVIEW, &TASK],
        ).await?;
        client.batch_execute(
            "CREATE FUNCTION fixture_refuse_repair_audit() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN RAISE EXCEPTION 'fixture audit write refused'; END; $$;
             CREATE TRIGGER fixture_refuse_repair_audit BEFORE INSERT ON task_lifecycle_events
             FOR EACH ROW EXECUTE FUNCTION fixture_refuse_repair_audit();",
        ).await?;
        assert!(
            call_close_tool(&registry, tool, LINK_CALLER, args.clone())
                .await
                .is_err()
        );
        let marker: String = client
            .query_one(
                "SELECT closed_commit_sha FROM tasks WHERE id = $1::text::uuid",
                &[&TASK],
            )
            .await?
            .get(0);
        assert_eq!(marker, base);
        client
            .batch_execute("DROP TRIGGER fixture_refuse_repair_audit ON task_lifecycle_events")
            .await?;
        // A superseded lease, then a revoked one, refuses the repair. The live lease applies it.
        let token = "task-mcp-repair-test";
        client
            .execute(
                "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ($1, 2, 'fixture')",
                &[&token],
            )
            .await?;
        for revoked in [false, true] {
            repair_pool.rebind_fence(WriteFence::new(token, 1 + i64::from(revoked)));
            if revoked {
                repair_pool.revoke_fence();
            }
            assert!(
                call_close_tool(&registry, tool, LINK_CALLER, args.clone())
                    .await
                    .is_err(),
                "revoked: {revoked}"
            );
            let kept: Value = client
                .query_one(
                    "SELECT to_jsonb(t) - 'updated_at' FROM tasks t WHERE id = $1::text::uuid",
                    &[&TASK],
                )
                .await?
                .get(0);
            assert_eq!(kept, before, "revoked: {revoked}");
        }
        repair_pool.rebind_fence(WriteFence::new(token, 2));
        let applied = call_close_tool(&registry, tool, LINK_CALLER, args).await?;
        assert_eq!(applied["applied"], true, "{applied}");
        let after: Value = client
            .query_one(
                "SELECT to_jsonb(t) - 'updated_at' FROM tasks t WHERE id = $1::text::uuid",
                &[&TASK],
            )
            .await?
            .get(0);
        let mut expected = before;
        expected["closed_commit_sha"] = json!(candidate);
        assert_eq!(after, expected);
        let audit = client.query(
            "SELECT reason, from_state, to_state FROM task_lifecycle_events WHERE task_id = $1::text::uuid",
            &[&TASK],
        ).await?;
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].get::<_, String>("from_state"), "closed");
        assert_eq!(audit[0].get::<_, String>("to_state"), "closed");
        assert!(audit[0].get::<_, String>("reason").contains(REVIEW));
        Ok(())
    })
}

struct ForeignPathsFixture;

impl ForeignClosePaths for ForeignPathsFixture {
    fn foreign_dirty<'a>(
        &'a self,
        owner: &'a str,
        project: &'a str,
        checkout: &'a Path,
        paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, Option<BTreeSet<String>>> {
        Box::pin(async move {
            assert_eq!(owner, LINK_OWNER);
            assert_eq!(project, LINK_PROJECT);
            assert!(checkout.is_absolute());
            assert_eq!(paths, &BTreeSet::from(["foreign.txt".into()]));
            Some(paths.clone())
        })
    }
}

#[test]
fn close_attribution_excludes_foreign_dirt_but_preserves_the_owners_edit() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        seed_link_claim_grant(&client).await?;
        let checkout = CloseCheckout::create()?;
        for path in ["foreign.txt", "mine.txt"] {
            fs::write(checkout.0.join(path), "base\n")?;
        }
        checkout.git(&["add", "foreign.txt", "mine.txt"])?;
        checkout.git(&["commit", "-m", "base"])?;
        for path in ["foreign.txt", "mine.txt"] {
            fs::write(checkout.0.join(path), "dirty\n")?;
        }
        let root = checkout.0.to_str().unwrap();
        let other_checkout = format!("{root}/other");
        client
            .execute(
                "INSERT INTO project_checkouts (machine_id, project_id, root_path)
             VALUES ($1::text::uuid, $2::text::uuid, $3)",
                &[&MACHINE, &LINK_PROJECT, &root],
            )
            .await?;
        client.execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, $2)",
            &[&LINK_OWNER, &json!({
                "task_edited_files": { (LINK_TASK): ["foreign.txt", "mine.txt"] },
                "task_edited_file_checkouts": { (LINK_TASK): { (root): ["foreign.txt", "mine.txt"] } },
                "session_dirty_files": ["mine.txt", "foreign.txt"],
                "session_dirty_file_checkouts": {
                    (root): ["mine.txt"],
                    (other_checkout): ["foreign.txt"]
                }
            })],
        ).await?;
        let request = CloseEnvelope {
            task_id: LINK_TASK,
            session_id: Some(LINK_CALLER),
            machine_id: MACHINE,
            reason: "done",
            project_path: Some(&checkout.0),
            commit_sha: None,
            superseded_by: None,
            expected_closure_revision: None,
        };
        let preview = prepare_close_envelope_with_ownership(
            pool(&url)?.as_ref(),
            &request,
            &ForeignPathsFixture,
        )
        .await?;
        let facts = preview.snapshot.facts;
        assert_eq!(facts["attribution_complete"], true);
        assert_eq!(facts["dirty_checkouts"][root], json!(["mine.txt"]));
        assert_eq!(facts["task_files_clean"], false);
        Ok(())
    })
}
