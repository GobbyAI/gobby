use anyhow::Result;
use gobby_tasks::query::{ListFilters, list_tasks_snapshot};
use gobby_tasks::{
    DependencyDirection, TaskQueue, dependency_cycles, dependency_tree, list_cross_project_tasks,
    list_task_ids, queue_task_ids, search_tasks,
};
use serde_json::json;
use tokio_postgres::Client;

mod support;
use support::{
    BLOCKED, BLOCKED_CHILD, BLOCKER, CHILD, FOREIGN, PROJECT, ROOT, add_edge, with_database,
};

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
