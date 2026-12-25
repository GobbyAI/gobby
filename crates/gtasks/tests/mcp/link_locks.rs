//! A reviewing link locks the caller's and the target's session rows. A message insert checks
//! foreign keys on the same two rows, in either order, and must not deadlock with it.

use anyhow::Context;

use super::*;

const LIMIT: Duration = Duration::from_secs(20);

/// Waits until `count` connections of this test's database wait for a lock.
async fn lock_waits(observer: &Client, count: i64) -> Result<()> {
    while observer
        .query_one(
            "SELECT count(*) FROM pg_stat_activity
             WHERE datname = current_database() AND cardinality(pg_blocking_pids(pid)) > 0",
            &[],
        )
        .await?
        .get::<_, i64>(0)
        < count
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(())
}

#[test]
fn a_reviewing_link_does_not_deadlock_with_message_inserts() -> Result<()> {
    with_database_url(async |url, observer| {
        seed_guarded_links(&observer).await?;
        // The caller may link for the owner: the owner runs it as a child on this task.
        observer
            .execute(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                         provider, status, prompt, task_id)
                 VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3::text::uuid,
                         'codex', 'pending', 'fixture', $4::text::uuid)",
                &[&MACHINE, &LINK_OWNER, &LINK_CALLER, &LINK_TASK],
            )
            .await?;
        let registry = registry(gobby_tasks::mcp::claim_candidate_fragments(
            pool(&url)?,
            MACHINE.parse()?,
            None,
            None,
            None,
        ))?;
        let others = pool(&url)?;
        let (mut holder, sender) = (others.get().await?, others.get().await?);
        for (from, to) in [(LINK_CALLER, LINK_OWNER), (LINK_OWNER, LINK_CALLER)] {
            // The link locks the owner first: its id sorts first. An ordinary update of the
            // caller stops the link there. It does not stop a foreign key check.
            let update = holder.transaction().await?;
            update
                .execute(
                    "UPDATE sessions SET updated_at = NOW() WHERE id = $1::text::uuid",
                    &[&LINK_CALLER],
                )
                .await?;
            let link = call_guarded_link(
                &registry,
                LINK_CALLER,
                json!({"task_id": "#1", "action": "reviewing", "session_id": LINK_OWNER}),
            );
            let send = async {
                lock_waits(&observer, 1).await?;
                let insert = async {
                    sender
                        .execute(
                            "INSERT INTO inter_session_messages
                             (id, from_session, to_session, content, priority, sent_at,
                              message_type, metadata_json)
                             VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, 'fixture',
                              'normal', NOW(), 'message', NULL)",
                            &[&from, &to],
                        )
                        .await
                };
                tokio::pin!(insert);
                let sent = tokio::select! {
                    sent = &mut insert => Some(sent),
                    waits = lock_waits(&observer, 2) => {
                        waits?;
                        None
                    }
                };
                update.commit().await?;
                anyhow::Ok(match sent {
                    Some(sent) => sent,
                    None => insert.await,
                })
            };
            let (linked, sent) = tokio::time::timeout(LIMIT, async { tokio::join!(link, send) })
                .await
                .context("the link and the message insert did not end")?;
            let refused = sent?.err().and_then(|error| error.code().cloned());
            assert_eq!(
                (linked.map_err(|error| format!("{error:?}")), refused),
                (Ok(json!({})), None),
                "(link, message refusal) for a message from {from} to {to}"
            );
        }
        Ok(())
    })
}
