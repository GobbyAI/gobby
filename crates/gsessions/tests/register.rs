use std::pin::pin;
use std::time::Duration;

use anyhow::{Result, anyhow};
use gobby_sessions::register::{Registration, register_local_session_in, register_session_in};
use uuid::Uuid;

mod support;

use support::{MACHINE, PROJECT, SESSION, with_session};

const OTHER_PROJECT: Uuid = Uuid::from_u128(0x32000000000040008000000000000007);
const RUN: Uuid = Uuid::from_u128(0x32000000000040008000000000000008);

fn root_session(project_id: Uuid) -> Registration<'static> {
    Registration {
        external_id: "new-external",
        source: "codex",
        machine_id: MACHINE,
        project_id,
        transcript_path: None,
        git_branch: None,
        parent_session_id: None,
        agent_run_id: None,
        agent_depth: 0,
        sandbox_enabled: None,
        sandbox_policy_hash: None,
    }
}

#[test]
fn registration_reuses_identity_and_moves_the_row_across_projects() -> Result<()> {
    with_session("active", async |pool| {
        let client = pool.get().await?;
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'fixture-away')",
                &[&OTHER_PROJECT],
            )
            .await?;
        let original = root_session(PROJECT);
        let first = pool
            .transaction(None, async |tx| -> Result<_> {
                Ok(register_session_in(tx, &original).await?)
            })
            .await?;
        assert_ne!(first.id, Uuid::nil());
        assert_eq!(first.project_id, PROJECT);
        assert_eq!(first.seq_num, Some(10));
        assert_eq!(first.status.as_deref(), Some("active"));

        let metadata = Registration {
            git_branch: Some("synthetic-branch"),
            ..original
        };
        let same = pool
            .transaction(None, async |tx| -> Result<_> {
                Ok(register_session_in(tx, &metadata).await?)
            })
            .await?;
        assert_eq!(same.id, first.id);
        assert_eq!(same.seq_num, first.seq_num);
        assert_eq!(same.git_branch.as_deref(), Some("synthetic-branch"));
        let other = root_session(OTHER_PROJECT);
        let moved = pool
            .transaction(None, async |tx| -> Result<_> {
                Ok(register_session_in(tx, &other).await?)
            })
            .await?;
        assert_eq!(moved.id, first.id);
        assert_eq!(moved.project_id, OTHER_PROJECT);
        assert_eq!(moved.seq_num, Some(1));
        let row_count: i64 = client
            .query_one(
                "SELECT count(*) FROM sessions WHERE external_id = 'new-external'",
                &[],
            )
            .await?
            .get(0);
        assert_eq!(row_count, 1);
        Ok(())
    })
}

/// Only an identity that another machine owns is `None`. A machine that is not enrolled yet
/// shares that refusal's error class, and must stay an error.
#[test]
fn only_an_identity_another_machine_owns_is_refused_for_good() -> Result<()> {
    with_session("active", async |pool| {
        let client = pool.get().await?;
        let elsewhere = Uuid::new_v4();
        let register = async |machine_id| {
            pool.transaction(None, async |tx| -> Result<_> {
                let registration = Registration {
                    machine_id,
                    ..root_session(PROJECT)
                };
                Ok(register_local_session_in(tx, &registration).await?)
            })
            .await
        };
        assert!(register(elsewhere).await.is_err(), "not enrolled");

        client
            .execute(
                "INSERT INTO machines (id, hostname, owner_user_id)
                 SELECT $1, 'fixture-elsewhere', owner_user_id FROM machines WHERE id = $2",
                &[&elsewhere, &MACHINE],
            )
            .await?;
        let own = register(MACHINE).await?.expect("this machine's session");
        let refused = register(elsewhere).await?;
        assert!(refused.is_none(), "another machine owns it");
        let rows = client
            .query(
                "SELECT id, machine_id FROM sessions WHERE external_id = 'new-external'",
                &[],
            )
            .await?;
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].get(0), rows[0].get(1)), (own.id, MACHINE));
        Ok(())
    })
}

#[test]
fn registration_persists_child_lineage_and_sandbox_policy_only_after_caller_commit() -> Result<()> {
    with_session("active", async |pool| {
        let client = pool.get().await?;
        client
            .execute(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt)
             VALUES ($1, $2, $3, 'codex', 'fixture')",
                &[&RUN, &MACHINE, &SESSION],
            )
            .await?;
        let hash = "a".repeat(64);
        let child = Registration {
            external_id: "child-external",
            parent_session_id: Some(SESSION),
            agent_run_id: Some(RUN),
            agent_depth: 1,
            sandbox_enabled: Some(true),
            sandbox_policy_hash: Some(&hash),
            ..root_session(PROJECT)
        };
        let cancelled = pool
            .transaction(None, async |tx| -> Result<()> {
                let pending = register_session_in(tx, &child).await?;
                assert_eq!(pending.parent_session_id, Some(SESSION));
                assert_eq!(pending.agent_run_id, Some(RUN));
                assert_eq!(pending.agent_depth, Some(1));
                assert_eq!(pending.sandbox_policy_hash.as_deref(), Some(hash.as_str()));
                Err(anyhow!("fixture caller cancelled child registration"))
            })
            .await;
        assert_eq!(
            cancelled.unwrap_err().to_string(),
            "fixture caller cancelled child registration"
        );
        assert!(
            client
                .query_opt(
                    "SELECT id FROM sessions WHERE external_id = 'child-external'",
                    &[],
                )
                .await?
                .is_none()
        );

        let child = pool
            .transaction(None, async |tx| -> Result<_> {
                Ok(register_session_in(tx, &child).await?)
            })
            .await?;
        let row = client
            .query_one(
                "SELECT parent_session_id, agent_run_id, agent_depth, external_id,
                    sandbox_enabled, sandbox_policy_hash
             FROM sessions WHERE id = $1",
                &[&child.id],
            )
            .await?;
        assert_eq!(row.get::<_, Uuid>(0), SESSION);
        assert_eq!(row.get::<_, Uuid>(1), RUN);
        assert_eq!(row.get::<_, i32>(2), 1);
        assert_eq!(row.get::<_, &str>(3), "child-external");
        assert!(row.get::<_, bool>(4));
        assert_eq!(row.get::<_, String>(5), hash);
        Ok(())
    })
}

/// An expiry that commits while a registration is under way stays in force, because only the
/// session itself may revive its row.
#[test]
fn registration_keeps_an_expiry_that_commits_while_it_waits() -> Result<()> {
    with_session("active", async |pool| {
        let mut client = pool.get().await?;
        let expiry = client.transaction().await?;
        expiry
            .execute(
                "UPDATE sessions SET status = 'expired' WHERE id = $1",
                &[&SESSION],
            )
            .await?;
        let same = Registration {
            external_id: "fixture-session",
            git_branch: Some("late-branch"),
            ..root_session(PROJECT)
        };
        let mut registration = pin!(pool.transaction(None, async |tx| -> Result<_> {
            Ok(register_session_in(tx, &same).await?)
        }));
        let awaited = async {
            loop {
                let waiting: bool = expiry
                    .query_one(
                        "SELECT EXISTS (
                             SELECT 1 FROM pg_locks
                             WHERE NOT granted AND locktype = 'transactionid'
                               AND transactionid = pg_current_xact_id()::xid)",
                        &[],
                    )
                    .await?
                    .get(0);
                if waiting {
                    return Ok::<_, anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::select! {
            early = &mut registration => {
                early?;
                return Err(anyhow!("the registration finished without waiting for the expiry"));
            }
            seen = awaited => seen?,
        }
        expiry.commit().await?;
        let registered = registration.await?;
        assert_eq!(registered.id, SESSION);
        assert_eq!(registered.status.as_deref(), Some("expired"));
        assert_eq!(registered.git_branch, None);
        let stored: String = pool
            .get()
            .await?
            .query_one("SELECT status FROM sessions WHERE id = $1", &[&SESSION])
            .await?
            .get(0);
        assert_eq!(stored, "expired");
        Ok(())
    })
}
