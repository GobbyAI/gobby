use std::sync::Arc;
use std::time::Duration;

use gobby_workflows::engine::observers::{HubObserverReads, ObserverRead, TaskLink, TaskRow};
use serde_json::json;
use time::OffsetDateTime;
use uuid::Uuid;

use super::{fixture_pool, fixture_runtime, migrated_database, seed_step_fixture};

#[test]
fn isolated_observer_projection_reads_transitive_lineage() {
    let Some(db) = migrated_database() else {
        return;
    };
    let root = Uuid::from_u128(240);
    let child = Uuid::from_u128(241);
    let grandchild = Uuid::from_u128(242);
    seed_step_fixture(db.url(), root);
    let pool = Arc::new(fixture_pool(db.url()));
    let reads = HubObserverReads::new(pool.clone());
    fixture_runtime().block_on(async {
        let client = pool.get().await.expect("fixture client");
        client
            .execute(
                "INSERT INTO sessions
                 (id, external_id, machine_id, source, project_id, seq_num, parent_session_id)
                 SELECT $2, 'fixture-child', machine_id, source, project_id, 2, id
                 FROM sessions WHERE id = $1",
                &[&root, &child],
            )
            .await
            .expect("seed the child session");
        client
            .execute(
                "INSERT INTO sessions
                 (id, external_id, machine_id, source, project_id, seq_num, parent_session_id)
                 SELECT $2, 'fixture-grandchild', machine_id, source, project_id, 3, id
                 FROM sessions WHERE id = $1",
                &[&child, &grandchild],
            )
            .await
            .expect("seed the grandchild session");
        drop(client);

        assert_eq!(
            reads.is_ancestor(root, grandchild).await,
            ObserverRead::Available(true)
        );
        for (ancestor, descendant) in [(grandchild, root), (root, root), (root, Uuid::nil())] {
            assert_eq!(
                reads.is_ancestor(ancestor, descendant).await,
                ObserverRead::Available(false)
            );
        }
    });
}

#[test]
fn isolated_observer_projection_reads_task_fields_and_scopes_references() {
    let Some(db) = migrated_database() else {
        return;
    };
    let session = Uuid::from_u128(243);
    let task = Uuid::from_u128(244);
    let foreign_task = Uuid::from_u128(245);
    let foreign_project = Uuid::from_u128(246);
    let missing = Uuid::from_u128(247);
    let project = Uuid::from_u128(45);
    let labels = json!(["fixture"]);
    let skills = json!(["example-skill"]);
    seed_step_fixture(db.url(), session);
    let pool = Arc::new(fixture_pool(db.url()));
    let reads = HubObserverReads::new(pool.clone());
    fixture_runtime().block_on(async {
        let client = pool.get().await.expect("fixture client");
        client
            .execute("INSERT INTO projects (id, name) VALUES ($1, 'fixture-foreign')", &[&foreign_project])
            .await
            .expect("seed a second project");
        client
            .execute(
                "INSERT INTO tasks (id, project_id, title, seq_num, claimed_by_session_id,
                   is_escalated, escalated_at, labels, additional_skills, validation_criteria, category)
                 VALUES ($1, $2, 'fixture-escalated', 7, $3, true,
                   '2000-01-01T00:00:00Z', $4, $5, 'fixture criteria', 'fixture category')",
                &[&task, &project, &session, &labels, &skills],
            )
            .await
            .expect("seed the task projection fields");
        client
            .execute(
                "INSERT INTO tasks (id, project_id, title, seq_num, closed_at, closed_reason)
                 VALUES ($1, $2, 'fixture-closed', 7, '2000-01-02T00:00:00Z', 'fixture')",
                &[&foreign_task, &foreign_project],
            )
            .await
            .expect("seed the same sequence in the foreign project");
        drop(client);

        let expected = ObserverRead::Available(TaskRow {
            id: task.to_string(),
            seq_num: Some(7),
            claimed_by_session_id: Some(session.to_string()),
            is_escalated: true,
            escalated_at: Some(OffsetDateTime::from_unix_timestamp(946_684_800).expect("fixture date")),
            labels: Some(labels),
            additional_skills: Some(skills),
            validation_criteria: Some("fixture criteria".into()),
            category: Some("fixture category".into()),
            ..TaskRow::default()
        });
        let id = task.to_string();
        let project_id = project.to_string();
        let foreign_project_id = foreign_project.to_string();
        assert_eq!(reads.task(&id).await, expected);
        assert_eq!(reads.task_by_ref(None, &id).await, expected);
        for reference in ["#7", "7", "step-fixture#7", id.as_str()] {
            assert_eq!(reads.task_by_ref(Some(&project_id), reference).await, expected);
        }
        assert_eq!(
            reads.task_by_ref(Some(&foreign_project_id), "#7").await,
            ObserverRead::Available(TaskRow {
                id: foreign_task.to_string(),
                seq_num: Some(7),
                closed_at: Some(OffsetDateTime::from_unix_timestamp(946_771_200).expect("fixture date")),
                labels: Some(json!([])),
                ..TaskRow::default()
            })
        );
        assert_eq!(reads.task_by_ref(Some(&foreign_project_id), &id).await, ObserverRead::Missing);
        assert_eq!(
            reads.task_by_ref(Some(&project_id), "fixture-foreign#7").await,
            ObserverRead::Missing
        );
        assert_eq!(reads.task_by_ref(None, "#7").await, ObserverRead::Missing);
        assert_eq!(reads.task(&missing.to_string()).await, ObserverRead::Missing);
    });
}

#[test]
fn isolated_observer_projection_lists_task_owners_not_session_links() {
    let Some(db) = migrated_database() else {
        return;
    };
    let session = Uuid::from_u128(248);
    let owned = Uuid::from_u128(249);
    let linked = Uuid::from_u128(250);
    let project = Uuid::from_u128(45);
    seed_step_fixture(db.url(), session);
    let pool = Arc::new(fixture_pool(db.url()));
    let reads = HubObserverReads::new(pool.clone());
    fixture_runtime().block_on(async {
        let client = pool.get().await.expect("fixture client");
        client
            .execute(
                "INSERT INTO tasks (id, project_id, title, seq_num, claimed_by_session_id) VALUES
                 ($1, $3, 'fixture-owned', 7, $4), ($2, $3, 'fixture-linked', 8, NULL)",
                &[&owned, &linked, &project, &session],
            )
            .await
            .expect("seed owned and unowned tasks");
        client
            .execute(
                "INSERT INTO session_tasks (session_id, task_id, action) VALUES ($1, $2, 'claimed')",
                &[&session, &linked],
            )
            .await
            .expect("seed a claim link without current ownership");
        drop(client);

        assert_eq!(
            reads.claimed_tasks_of(session).await,
            ObserverRead::Available(vec![TaskRow {
                id: owned.to_string(),
                seq_num: Some(7),
                claimed_by_session_id: Some(session.to_string()),
                labels: Some(json!([])),
                ..TaskRow::default()
            }])
        );
        assert_eq!(reads.claimed_tasks_of(Uuid::nil()).await, ObserverRead::Available(Vec::new()));
    });
}

#[test]
fn isolated_observer_projection_reads_link_actions_and_timestamps_in_order() {
    let Some(db) = migrated_database() else {
        return;
    };
    let session = Uuid::from_u128(251);
    let task = Uuid::from_u128(252);
    let project = Uuid::from_u128(45);
    seed_step_fixture(db.url(), session);
    let pool = Arc::new(fixture_pool(db.url()));
    let reads = HubObserverReads::new(pool.clone());
    fixture_runtime().block_on(async {
        let client = pool.get().await.expect("fixture client");
        client
            .execute(
                "INSERT INTO tasks (id, project_id, title) VALUES ($1, $2, 'fixture-linked')",
                &[&task, &project],
            )
            .await
            .expect("seed a linked task");
        client
            .execute(
                "INSERT INTO session_tasks (session_id, task_id, action, created_at) VALUES
                 ($1, $2, 'created', '2000-01-01T00:00:00Z'),
                 ($1, $2, 'claimed', '2000-01-02T00:00:00Z')",
                &[&session, &task],
            )
            .await
            .expect("seed distinct links and timestamps");
        drop(client);

        assert_eq!(
            reads.session_task_links(session).await,
            ObserverRead::Available(vec![
                TaskLink {
                    action: "claimed".into(),
                    link_created_at: Some(
                        OffsetDateTime::from_unix_timestamp(946_771_200).expect("fixture date")
                    ),
                },
                TaskLink {
                    action: "created".into(),
                    link_created_at: Some(
                        OffsetDateTime::from_unix_timestamp(946_684_800).expect("fixture date")
                    ),
                },
            ])
        );
        assert_eq!(
            reads.session_task_links(Uuid::nil()).await,
            ObserverRead::Available(Vec::new())
        );
    });
}

#[test]
fn isolated_observer_projection_reports_task_statement_deadline() {
    let Some(db) = migrated_database() else {
        return;
    };
    let pool = Arc::new(fixture_pool(db.url()));
    let reads = HubObserverReads::new(pool.clone());
    fixture_runtime().block_on(async {
        let holder = pool.get().await.expect("fixture lock holder");
        holder
            .batch_execute("BEGIN; RESET ROLE; LOCK TABLE tasks IN ACCESS EXCLUSIVE MODE")
            .await
            .expect("hold the fixture tasks table lock");
        let reader = pool.get().await.expect("fixture reader");
        reader
            .batch_execute("SET statement_timeout = '1s'")
            .await
            .expect("bound the fixture reader's statements");
        drop(reader);

        let outcome =
            tokio::time::timeout(Duration::from_secs(4), reads.claimed_tasks_of(Uuid::nil())).await;
        holder
            .batch_execute("ROLLBACK")
            .await
            .expect("release the fixture lock");
        assert_eq!(
            outcome.expect("the observer read returns"),
            ObserverRead::Deadline
        );
    });
}

#[test]
fn isolated_observer_projection_keeps_task_backend_failure_unavailable() {
    let Some(db) = migrated_database() else {
        return;
    };
    let pool = Arc::new(fixture_pool(db.url()));
    let reads = HubObserverReads::new(pool.clone());
    fixture_runtime().block_on(async {
        let client = pool.get().await.expect("fixture client");
        client
            .batch_execute("RESET ROLE; ALTER TABLE tasks RENAME TO fixture_unavailable_tasks")
            .await
            .expect("make the tasks table unavailable in the isolated database");
        drop(client);

        assert_eq!(
            reads.task(&Uuid::nil().to_string()).await,
            ObserverRead::Unavailable
        );
        assert_eq!(
            reads.session_task_links(Uuid::nil()).await,
            ObserverRead::Unavailable
        );
    });
}
