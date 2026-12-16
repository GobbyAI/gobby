use anyhow::Result;
use gobby_tasks::write::crud::{
    DeleteMode, TaskPatch, WriteWithCloseError, delete_task_with_close, update_task_with_close,
};

use super::support::BLOCKER;
use super::{
    BROKEN_ATTESTATION, CHILD, CloseRefusal, ClosureEvaluationError, ClosureSnapshot, Outcome,
    ROOT, Scripted, block, closed, with_close_database,
};

#[test]
fn reparent_closes_vacated_parent_and_its_ancestor() -> Result<()> {
    with_close_database(async |client, pool| {
        client
            .execute(
                "UPDATE tasks SET parent_task_id = $1::text::uuid WHERE id = $2::text::uuid",
                &[&BLOCKER, &ROOT],
            )
            .await?;
        let evaluator = Scripted::allowing();
        let patch = TaskPatch {
            parent_task_id: Some(None),
            ..TaskPatch::default()
        };
        update_task_with_close(&pool, CHILD, &patch, &evaluator).await?;
        let parent: Option<String> = client
            .query_one(
                "SELECT parent_task_id::text FROM tasks WHERE id = $1::text::uuid",
                &[&CHILD],
            )
            .await?
            .get(0);
        assert_eq!(parent, None);
        assert_eq!(closed(&client, CHILD).await?, (false, None, None));
        for task in [ROOT, BLOCKER] {
            assert_eq!(
                closed(&client, task).await?,
                (true, Some("done".into()), None)
            );
        }
        assert_eq!(
            evaluator.evaluated(),
            [
                (ROOT.into(), "ancestor".into()),
                (BLOCKER.into(), "ancestor".into()),
            ]
        );
        Ok(())
    })
}

#[test]
fn delete_closes_vacated_parent_without_session_attribution() -> Result<()> {
    with_close_database(async |client, pool| {
        let evaluator = Scripted::allowing();
        let deleted =
            delete_task_with_close(&pool, CHILD, DeleteMode::default(), &evaluator).await?;
        assert!(deleted.found);
        assert_eq!(
            closed(&client, ROOT).await?,
            (true, Some("done".into()), None)
        );
        assert_eq!(evaluator.evaluated(), [(ROOT.into(), "ancestor".into())]);
        Ok(())
    })
}

#[test]
fn denied_or_unevaluated_parent_stays_open_after_delete() -> Result<()> {
    let outcomes: [fn(&ClosureSnapshot) -> Outcome; 2] = [
        |snapshot| Ok(block(snapshot, &["ancestor evidence missing"])),
        |_| Err(ClosureEvaluationError::TimedOut),
    ];
    for outcome in outcomes {
        with_close_database(async |client, pool| {
            let evaluator = Scripted::new(outcome);
            delete_task_with_close(&pool, CHILD, DeleteMode::default(), &evaluator).await?;
            assert!(
                client
                    .query_opt("SELECT id FROM tasks WHERE id = $1::text::uuid", &[&CHILD])
                    .await?
                    .is_none()
            );
            assert_eq!(closed(&client, ROOT).await?, (false, None, None));
            assert_eq!(evaluator.evaluated(), [(ROOT.into(), "ancestor".into())]);
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn ancestor_capture_failure_preserves_committed_delete() -> Result<()> {
    with_close_database(async |client, pool| {
        client
            .execute(
                "INSERT INTO task_comments (id, task_id, author, author_type, body)
                 VALUES ($1::text::uuid, $2::text::uuid, 'tester', 'task_attestation', 'not a record')",
                &[&BROKEN_ATTESTATION, &ROOT],
            )
            .await?;
        let evaluator = Scripted::allowing();
        let result = delete_task_with_close(&pool, CHILD, DeleteMode::default(), &evaluator).await;
        assert!(
            client
                .query_opt("SELECT id FROM tasks WHERE id = $1::text::uuid", &[&CHILD])
                .await?
                .is_none()
        );
        assert_eq!(closed(&client, ROOT).await?, (false, None, None));
        assert!(evaluator.evaluated().is_empty());
        assert!(
            matches!(
                result,
                Err(WriteWithCloseError::AfterCommit(
                    CloseRefusal::SnapshotUnavailable(_)
                ))
            ),
            "{result:?}"
        );
        Ok(())
    })
}

#[test]
fn setting_the_same_parent_does_not_start_a_walk() -> Result<()> {
    with_close_database(async |client, pool| {
        let evaluator = Scripted::allowing();
        let patch = TaskPatch {
            parent_task_id: Some(Some(ROOT.into())),
            ..TaskPatch::default()
        };
        update_task_with_close(&pool, CHILD, &patch, &evaluator).await?;
        assert!(evaluator.evaluated().is_empty());
        assert_eq!(closed(&client, ROOT).await?, (false, None, None));
        Ok(())
    })
}
