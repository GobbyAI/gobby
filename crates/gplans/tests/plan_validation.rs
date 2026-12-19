#![cfg(unix)]

use std::{collections::BTreeSet, path::Path, time::Duration};

use anyhow::Result;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_plans::{
    completed_sections::CompletedSectionsError,
    plan_validation::{PlanCompletionOutcome, ReadyForLint, validate_plan_through_completion},
};
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use tokio_postgres::NoTls;
use uuid::{Uuid, uuid};

const PRIMARY: Uuid = uuid!("10000000-0000-0000-0000-000000000001");

const PLAN: &str = "## P1 Build\nkind: framing\n\
    ### A1 Deliver one\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/one.rs\n\
    ### A2 Deliver two\nkind: deliverable\n**Acceptance:**\n- A2.1 - file: src/two.rs\n";

/// A1 owned by a delivered task, A2 by an open task with no recorded commit.
const SEED: &str = "
    INSERT INTO projects (id, name) VALUES ('10000000-0000-0000-0000-000000000001', 'sample-one');
    INSERT INTO tasks (id, project_id, title, validation_criteria, labels, closed_at, closed_reason)
    VALUES ('30000000-0000-0000-0000-000000000001', '10000000-0000-0000-0000-000000000001',
            'Delivered owner', 'Criteria', '[\"covers:7:A1:A1.1\"]',
            TIMESTAMPTZ '2026-02-01 00:00:00Z', 'done'),
           ('30000000-0000-0000-0000-000000000002', '10000000-0000-0000-0000-000000000001',
            'Open owner', 'Criteria', '[\"covers:7:A2:A2.1\"]', NULL, NULL);";

const HIDE_TASKS: &str = "ALTER TABLE tasks RENAME TO hidden_tasks;";

#[test]
fn a_ready_plan_carries_its_structure_and_completed_sections() -> Result<()> {
    with_tasks(SEED, async |pool| {
        let outcome = validate(&pool, PLAN.as_bytes()).await;
        let ready = match outcome {
            PlanCompletionOutcome::Ready(ready) => ready,
            other => panic!("plan is ready for lint: {other:?}"),
        };
        let ReadyForLint {
            structure,
            completed,
            executed,
        } = ready;
        assert_eq!(structure.plan_id, "7");
        assert_eq!(structure.deliverable_count, 2);
        assert_eq!(completed, BTreeSet::from(["A1"]));
        assert_eq!(executed, BTreeSet::from(["A1"]));
        Ok(())
    })
}

/// PLAN with each deliverable targeting a file near the production ceiling.
const GROWTH_PLAN: &str = "## P1 Build\nkind: framing\n\
    ### A1 Deliver one\nkind: deliverable\nTargets:\n- `src/one.py::item`\n\n\
    **Acceptance:**\n- A1.1 - file: src/one.py\n\
    ### A2 Deliver two\nkind: deliverable\nTargets:\n- `src/two.py::item`\n\n\
    **Acceptance:**\n- A2.1 - file: src/two.py\n";

/// Python 3.14.3 `lint_plan_document` on GROWTH_PLAN with A1 executed reports growth for A2
/// alone: semantic lint exempts the executed sections from the growth check.
#[test]
fn a_ready_plan_lints_with_its_executed_sections_exempt() -> Result<()> {
    let base = tempfile::tempdir()?;
    let root = base.path().join("repo");
    std::fs::create_dir_all(root.join("src"))?;
    for name in ["src/one.py", "src/two.py"] {
        std::fs::write(root.join(name), "x = 1\n".repeat(900))?;
    }
    with_tasks(SEED, async |pool| {
        let ready = match validate(&pool, GROWTH_PLAN.as_bytes()).await {
            PlanCompletionOutcome::Ready(ready) => ready,
            other => panic!("plan is ready for lint: {other:?}"),
        };
        assert_eq!(ready.executed, BTreeSet::from(["A1"]));
        let result = ready.semantic_lint(Some(&root));
        let found: Vec<(&str, &str)> = result
            .issues
            .iter()
            .map(|issue| (issue.code, issue.section_id.as_str()))
            .collect();
        assert_eq!(found, [("production-size-growth", "A2")]);
        assert!(result.warnings.is_empty());
        Ok(())
    })
}

#[test]
fn a_structural_failure_reads_nothing() -> Result<()> {
    with_tasks(&format!("{SEED}{HIDE_TASKS}"), async |pool| {
        let no_phases = "### A1 Deliver one\nkind: deliverable\n**Acceptance:**\n\
                         - A1.1 - file: src/one.rs\n";
        let outcome = validate(&pool, no_phases.as_bytes()).await;
        assert!(
            matches!(&outcome, PlanCompletionOutcome::Structural(errors) if !errors.is_empty()),
            "structural errors before any owner read: {outcome:?}"
        );
        Ok(())
    })
}

#[test]
fn a_failed_owner_lookup_makes_exemptions_unavailable() -> Result<()> {
    with_tasks(&format!("{SEED}{HIDE_TASKS}"), async |pool| {
        let outcome = validate(&pool, PLAN.as_bytes()).await;
        assert!(
            matches!(
                &outcome,
                PlanCompletionOutcome::ExemptionsUnavailable(
                    CompletedSectionsError::OwnersUnavailable(_)
                )
            ),
            "failed owner lookup: {outcome:?}"
        );
        Ok(())
    })
}

async fn validate<'a>(pool: &Pool, bytes: &'a [u8]) -> PlanCompletionOutcome<'a> {
    validate_plan_through_completion(pool, PRIMARY, Path::new("task-7.md"), bytes, None, None).await
}

fn with_tasks(seed: &str, test: impl AsyncFnOnce(Pool) -> Result<()>) -> Result<()> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let (client, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
            let connection = tokio::spawn(connection);
            let seeded = client.batch_execute(seed).await;
            drop(client);
            connection.await??;
            seeded?;
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-plans-validation-tests".to_owned(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            test(pool).await
        });
    database.teardown()?;
    result
}
