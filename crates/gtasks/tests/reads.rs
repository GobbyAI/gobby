use anyhow::Result;
use gobby_tasks::graph::enriched_dependency_tree;
use gobby_tasks::query::{ListFilters, QueueFilters, TaskPage, list_tasks_snapshot, queue_page};
use gobby_tasks::{
    DependencyDirection, TaskLineageError, TaskQueue, dependency_cycles, dependency_tree,
    list_cross_project_tasks, list_task_ids, queue_task_ids, search_tasks, task_lineage,
};
use serde_json::{Value, json};
use tokio_postgres::Client;
use uuid::Uuid;

mod operator_list;
mod support;
use support::{
    BLOCKED, BLOCKED_CHILD, BLOCKER, CHILD, FOREIGN, PROJECT, ROOT, add_edge, with_database,
};

#[test]
fn task_lineage_orders_parents_across_projects() -> Result<()> {
    with_database(async |client| {
        let root = Uuid::parse_str(ROOT)?;
        let child = Uuid::parse_str(CHILD)?;
        let foreign = Uuid::parse_str(FOREIGN)?;
        assert_eq!(task_lineage(&client, root).await?, [root]);
        client
            .execute(
                "UPDATE tasks SET parent_task_id = $1 WHERE id = $2",
                &[&foreign, &root],
            )
            .await?;
        assert_eq!(task_lineage(&client, child).await?, [child, root, foreign]);
        Ok(())
    })
}

#[test]
fn task_lineage_stops_before_the_first_repeat() -> Result<()> {
    with_database(async |client| {
        let root = Uuid::parse_str(ROOT)?;
        let child = Uuid::parse_str(CHILD)?;
        client
            .execute(
                "UPDATE tasks SET parent_task_id = $1 WHERE id = $2",
                &[&child, &root],
            )
            .await?;
        assert_eq!(task_lineage(&client, child).await?, [child, root]);
        Ok(())
    })
}

#[test]
fn task_lineage_includes_a_dangling_parent_but_refuses_a_missing_start() -> Result<()> {
    with_database(async |mut client| {
        let root = Uuid::parse_str(ROOT)?;
        let missing = Uuid::nil();
        let transaction = client.transaction().await?;
        transaction
            .batch_execute("SET CONSTRAINTS tasks_parent_task_id_fkey DEFERRED")
            .await?;
        transaction
            .execute(
                "UPDATE tasks SET parent_task_id = $1 WHERE id = $2",
                &[&missing, &root],
            )
            .await?;
        assert!(matches!(
            task_lineage(&transaction, missing).await,
            Err(TaskLineageError::NotFound(id)) if id == missing
        ));
        assert_eq!(task_lineage(&transaction, root).await?, [root, missing]);
        transaction.rollback().await?;
        Ok(())
    })
}

#[test]
fn task_lineage_keeps_database_errors_distinct() -> Result<()> {
    with_database(async |mut client| {
        let transaction = client.transaction().await?;
        assert!(transaction.batch_execute("SELECT 1 / 0").await.is_err());
        let result = task_lineage(&transaction, Uuid::parse_str(ROOT)?).await;
        assert!(matches!(result, Err(TaskLineageError::Database(_))));
        transaction.rollback().await?;
        Ok(())
    })
}

#[test]
fn list_matches_python() -> Result<()> {
    with_database(async |mut client| {
        assert_eq!(
            list_task_ids(&client, PROJECT, None, 2, 1).await?,
            [CHILD, BLOCKER],
        );
        assert_eq!(
            list_task_ids(&client, PROJECT, Some(BLOCKED), 50, 0).await?,
            [BLOCKED_CHILD],
        );
        let filters = ListFilters {
            project: Some(PROJECT),
            title_contains: Some("blocked"),
            ..ListFilters::default()
        };
        let page = list_tasks_snapshot(&mut client, &filters, 1, 1).await?;
        assert_eq!(page.total, 2);
        assert_eq!(page.rows.len(), 1);
        assert_eq!(page.rows[0].1["id"], BLOCKED_CHILD);
        Ok(())
    })
}

#[test]
fn readiness_matches_python() -> Result<()> {
    with_database(async |client| {
        assert_eq!(
            queue_task_ids(&client, PROJECT, TaskQueue::Ready, 50, 0).await?,
            [ROOT, CHILD, BLOCKER],
        );
        let blocked = queue_task_ids(&client, PROJECT, TaskQueue::Blocked, 50, 0).await?;
        assert!(blocked.iter().any(|id| id == BLOCKED), "{blocked:?}");
        assert!(!blocked.iter().any(|id| id == ROOT), "{blocked:?}");
        assert!(!blocked.iter().any(|id| id == FOREIGN), "{blocked:?}");

        client
            .execute(
                "WITH nodes AS (
                    SELECT depth, gen_random_uuid() AS id FROM generate_series(1, 101) AS depth
                 )
                 INSERT INTO tasks (id, project_id, parent_task_id, title)
                 SELECT n.id, $1::text::uuid, COALESCE(p.id, $2::text::uuid), 'depth-' || n.depth
                 FROM nodes n LEFT JOIN nodes p ON p.depth = n.depth - 1",
                &[&PROJECT, &ROOT],
            )
            .await?;
        let ids = client
            .query(
                "SELECT id::text FROM tasks WHERE title IN ('depth-100', 'depth-101') ORDER BY title",
                &[],
            )
            .await?;
        let at_depth: String = ids[0].get(0);
        let beyond_depth: String = ids[1].get(0);
        let ready = queue_task_ids(&client, PROJECT, TaskQueue::Ready, 200, 0).await?;
        assert!(ready.contains(&at_depth));
        assert!(!ready.contains(&beyond_depth));
        Ok(())
    })
}

/// A listing case: its name, filters, limit and offset, then the page's ids and the total.
type QueueCase<'a> = (&'a str, QueueFilters<'a>, i64, usize, &'a [&'a str], i64);

/// The ids of a page, with each brief projection naming the same task.
fn page_ids(page: &TaskPage) -> Vec<&str> {
    page.rows
        .iter()
        .map(|(full, brief)| {
            assert_eq!(full["id"], brief["id"]);
            full["id"].as_str().expect("a task id")
        })
        .collect()
}

/// `list_ready_tasks` (`storage/tasks/_queries.py:429-485`): each filter narrows before the
/// hierarchy is ordered, and the limit slices after it.
#[test]
fn ready_pages_match_python() -> Result<()> {
    with_database(async |mut client| {
        client
            .execute(
                "UPDATE tasks SET task_type = 'bug' WHERE id = $1::text::uuid",
                &[&CHILD],
            )
            .await?;
        let all = QueueFilters::default();
        let project = QueueFilters {
            project: Some(PROJECT),
            ..all
        };
        let priority = QueueFilters {
            priority: Some(1),
            ..all
        };
        let parent = QueueFilters {
            parent: Some(ROOT),
            ..all
        };
        let bugs = QueueFilters {
            task_type: Some("bug"),
            ..project
        };
        let empty = QueueFilters {
            project: Some(""),
            parent: Some(""),
            task_type: Some(""),
            ..all
        };
        let every: &[&str] = &[FOREIGN, ROOT, CHILD, BLOCKER];
        let cases: [QueueCase<'_>; 11] = [
            ("project", project, 10, 0, &[ROOT, CHILD, BLOCKER], 3),
            ("every project", all, 10, 0, every, 4),
            ("empty texts", empty, 10, 0, every, 4),
            ("priority", priority, 10, 0, &[FOREIGN, CHILD], 2),
            ("parent", parent, 10, 0, &[CHILD], 1),
            ("type", bugs, 10, 0, &[CHILD], 1),
            ("limit and offset", all, 2, 1, &[ROOT, CHILD], 4),
            ("past the end", all, 2, 9, &[], 4),
            ("limit 0", all, 0, 0, every, 4),
            ("limit -1", all, -1, 0, &[FOREIGN, ROOT, CHILD], 4),
            ("limit -9", all, -9, 0, &[], 4),
        ];
        for (name, filters, limit, offset, ids, total) in cases {
            let page = queue_page(&mut client, TaskQueue::Ready, &filters, limit, offset).await?;
            assert_eq!(page_ids(&page), ids, "{name}");
            assert_eq!(page.total, total, "{name}");
        }
        Ok(())
    })
}

/// `list_blocked_tasks` (`storage/tasks/_queries.py:488-527`) and `count_blocked_tasks`
/// (`storage/tasks/_aggregates.py:200-238`): the total counts every match, not the page.
#[test]
fn blocked_pages_match_python() -> Result<()> {
    with_database(async |mut client| {
        add_edge(&client, CHILD, BLOCKER).await?;
        add_edge(&client, FOREIGN, BLOCKER).await?;
        let all = QueueFilters::default();
        let project = QueueFilters {
            project: Some(PROJECT),
            ..all
        };
        let parent = QueueFilters {
            parent: Some(ROOT),
            ..project
        };
        let cases: [QueueCase<'_>; 4] = [
            ("project", project, 20, 0, &[CHILD, BLOCKED], 2),
            ("every project", all, 20, 0, &[FOREIGN, CHILD, BLOCKED], 3),
            ("second page", project, 1, 1, &[BLOCKED], 2),
            ("parent", parent, 20, 0, &[CHILD], 1),
        ];
        for (name, filters, limit, offset, ids, total) in cases {
            let page = queue_page(&mut client, TaskQueue::Blocked, &filters, limit, offset).await?;
            assert_eq!(page_ids(&page), ids, "{name}");
            assert_eq!(page.total, total, "{name}");
        }
        Ok(())
    })
}

#[test]
fn dependency_graph_matches_python() -> Result<()> {
    with_database(async |client| {
        assert_eq!(
            dependency_tree(&client, BLOCKED, DependencyDirection::Blockers, 1).await?,
            json!({"id": BLOCKED, "blockers": [{"id": BLOCKER, "_truncated": true}]}),
        );
        assert_eq!(
            dependency_tree(&client, BLOCKER, DependencyDirection::Blocking, 1).await?,
            json!({"id": BLOCKER, "blocking": [{"id": BLOCKED, "_truncated": true}]}),
        );
        assert_eq!(
            dependency_tree(&client, BLOCKED, DependencyDirection::Both, 0).await?,
            json!({"id": BLOCKED, "_truncated": true}),
        );
        assert!(dependency_cycles(&client).await?.is_empty());
        add_edge(&client, BLOCKER, BLOCKED).await?;
        assert!(dependency_cycles(&client).await?.into_iter().any(|cycle| {
            cycle.len() == 2
                && cycle.iter().any(|id| id == BLOCKER)
                && cycle.iter().any(|id| id == BLOCKED)
        }));
        Ok(())
    })
}

/// Python adds ref, title and task_type to each node after building the tree
/// (`tasks_dependency_routes.py:60-84`; recorded twin `tasks_http_dependencies_list_truncated`):
/// an agent reads the answer as JSON text, so the key order is part of it.
#[test]
fn an_enriched_tree_keeps_pythons_key_order() -> Result<()> {
    with_database(async |client| {
        let direction = DependencyDirection::Blockers;
        let tree = enriched_dependency_tree(&client, BLOCKED, direction, 1, None).await?;
        let expected = json!({
            "id": BLOCKED,
            "blockers": [{
                "id": BLOCKER, "_truncated": true, "ref": "#5",
                "title": "waiting prerequisite", "task_type": "task"
            }],
            "ref": "#3",
            "title": "blocked root",
            "task_type": "task",
        });
        assert_eq!(tree, expected);
        assert_eq!(tree.to_string(), expected.to_string());
        Ok(())
    })
}

#[test]
fn a_project_tree_stops_at_another_projects_task() -> Result<()> {
    with_database(async |client| {
        add_edge(&client, BLOCKED, FOREIGN).await?;
        // A task of the project that only the foreign one leads to.
        add_edge(&client, FOREIGN, CHILD).await?;
        let blockers = async |project| {
            let direction = DependencyDirection::Blockers;
            let tree = enriched_dependency_tree(&client, BLOCKED, direction, 10, project).await?;
            let ids = |node: &Value| -> Vec<String> {
                let nodes = node["blockers"].as_array().into_iter().flatten();
                nodes
                    .map(|node| node["id"].as_str().unwrap_or_default().to_owned())
                    .collect()
            };
            anyhow::Ok((ids(&tree), ids(&tree["blockers"][1])))
        };
        let [near, far, child] = [BLOCKER, FOREIGN, CHILD].map(str::to_owned);
        assert_eq!(
            blockers(None).await?,
            (vec![near.clone(), far], vec![child])
        );
        assert_eq!(blockers(Some(PROJECT)).await?, (vec![near], vec![]));

        let direction = DependencyDirection::Blocking;
        let tree = enriched_dependency_tree(&client, CHILD, direction, 10, Some(PROJECT)).await?;
        assert_eq!(tree.get("blocking"), None);
        Ok(())
    })
}

#[test]
fn search_matches_python() -> Result<()> {
    with_database(async |mut client| {
        assert_eq!(
            search_tasks(&mut client, PROJECT, "fox", 20, 0.0).await?,
            [(ROOT.to_owned(), 1.0)],
        );
        assert_eq!(
            search_tasks(&mut client, PROJECT, "\"fox trail\"", 20, 1.0).await?,
            [(ROOT.to_owned(), 1.0)],
        );
        assert!(
            search_tasks(&mut client, PROJECT, "fox", 20, 1.01)
                .await?
                .is_empty()
        );
        assert!(
            search_tasks(&mut client, PROJECT, "!?", 20, 0.0)
                .await?
                .is_empty()
        );
        Ok(())
    })
}

#[test]
fn hub_negative_limit_matches_postgres_error() -> Result<()> {
    with_database(async |client| {
        let oracle = client
            .query(
                "SELECT id FROM tasks ORDER BY updated_at DESC LIMIT $1",
                &[&-1_i64],
            )
            .await
            .expect_err("PostgreSQL rejects a negative LIMIT");
        let error = oracle
            .as_db_error()
            .expect("PostgreSQL error response")
            .message();
        assert_eq!(error, "LIMIT must not be negative");
        assert_eq!(
            list_cross_project_tasks(&client, -1).await,
            json!({"success": false, "error": error}),
        );
        let rows = list_cross_project_tasks(&client, 2).await;
        assert_eq!(rows["success"], true);
        assert_eq!(rows["count"], 2);
        assert_eq!(rows["tasks"][0]["id"], BLOCKER);
        assert_eq!(rows["tasks"][0]["state"]["name"], "open");
        Ok(())
    })
}

#[test]
fn read_queries_leave_db_unchanged() -> Result<()> {
    with_database(async |mut client| {
        let before = snapshot(&client).await?;
        list_task_ids(&client, PROJECT, None, 50, 0).await?;
        queue_task_ids(&client, PROJECT, TaskQueue::Ready, 50, 0).await?;
        dependency_tree(&client, BLOCKED, DependencyDirection::Both, 10).await?;
        search_tasks(&mut client, PROJECT, "fox", 20, 0.0).await?;
        list_cross_project_tasks(&client, 50).await;
        assert_eq!(snapshot(&client).await?, before);
        Ok(())
    })
}

async fn snapshot(client: &Client) -> Result<(String, String)> {
    let row = client
        .query_one(
            "SELECT (SELECT jsonb_agg(to_jsonb(t) ORDER BY id)::text FROM tasks t),
                    (SELECT jsonb_agg(to_jsonb(d) ORDER BY id)::text FROM task_dependencies d)",
            &[],
        )
        .await?;
    Ok((row.get(0), row.get(1)))
}
