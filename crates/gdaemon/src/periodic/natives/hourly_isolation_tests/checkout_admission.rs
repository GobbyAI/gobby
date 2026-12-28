use gobby_core::postgres_pool::LockTarget;
use gobby_sessions::hook_rows::{HookRegistration, HookRows, RegistrationParent};
use gobby_sessions::mutate::{SessionLock, StatusSink};

use super::*;

mod recovery;
mod removal;

async fn register(fixture: &Fixture, external_id: &str, workspace: &Path) -> Result<Uuid> {
    let sink: StatusSink = Arc::new(|_| {});
    HookRows::new(&fixture.pool, &sink, None, fixture.machine)
        .register_session(HookRegistration {
            external_id,
            source: "codex",
            project_id: Some(fixture.project),
            machine_id: Some(fixture.machine),
            parent: RegistrationParent::Infer,
            transcript_path: None,
            git_branch: None,
            project_path: Some(path(workspace)?),
            terminal_context: None,
            workflow_name: None,
            agent_depth: 0,
            sandbox_enabled: None,
        })
        .await?
        .context("the hook still needs a session to process its message")
}

async fn workspace_for(fixture: &Fixture, session: Uuid) -> Result<Option<String>> {
    Ok(fixture
        .pool
        .get()
        .await?
        .query_one(
            "SELECT workspace_path FROM sessions WHERE id = $1",
            &[&session],
        )
        .await?
        .try_get(0)?)
}

#[tokio::test]
async fn registration_admitted_before_expiry_protects_the_checkout_before_binding() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let checkout = fixture.checkout(Kind::Worktree, "register-first")?;
    let descendant = checkout.join("nested");
    fs::create_dir(&descendant)?;
    let id = fixture
        .register_expired(Kind::Worktree, "register-first", &checkout)
        .await?;

    let external_id = "ordered-registration";
    let registration_lock = SessionLock::Registration {
        external_id,
        source: "codex",
        session_type: "terminal",
    };
    let mut blocker = fixture.pool.get().await?;
    let barrier = blocker.transaction().await?;
    let keys = registration_lock.keys();
    let lock_key = keys.first().context("registration lock key")?;
    let pid: i32 = barrier
        .query_one(
            "SELECT pg_backend_pid(), pg_advisory_xact_lock(hashtext($1))",
            &[&lock_key],
        )
        .await?
        .try_get(0)?;
    let observer = fixture.pool.get().await?;
    let waiting = async {
        loop {
            let blocked: bool = observer
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE datname = current_database()
                      AND $1 = ANY(pg_blocking_pids(pid)))",
                    &[&pid],
                )
                .await?
                .try_get(0)?;
            if blocked {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::task::yield_now().await;
        }
    };
    let registration = register(&fixture, external_id, &descendant);
    tokio::pin!(registration);
    tokio::select! {
        result = &mut registration => {
            result?;
            anyhow::bail!("registration bypassed the fixture's session lock");
        }
        result = tokio::time::timeout(Duration::from_secs(5), waiting) => result??,
    }
    drop(observer);

    let expiry = tokio::time::timeout(Duration::from_secs(5), fixture.run(EXPIRED_WORKTREES)).await;
    barrier.commit().await?;
    let session = tokio::time::timeout(Duration::from_secs(5), registration).await??;
    expiry.context("expiry must return while checkout admission is busy")??;

    assert!(checkout.join("tracked.txt").is_file());
    assert!(fixture.rows(Kind::Worktree).await?.contains(&id));
    assert_eq!(
        workspace_for(&fixture, session).await?.as_deref(),
        Some(path(&descendant)?)
    );
    Ok(())
}

#[tokio::test]
async fn a_retiring_clone_does_not_bind_the_hook_session() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let checkout = fixture.checkout(Kind::Clone, "retiring-clone")?;
    let id = fixture
        .register_expired(Kind::Clone, "retiring-clone", &checkout)
        .await?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE clones SET status = 'deleting' WHERE id = $1",
            &[&id],
        )
        .await?;

    let session = register(&fixture, "retiring-clone-hook", &checkout).await?;
    assert_eq!(workspace_for(&fixture, session).await?, None);
    assert!(checkout.is_dir());
    Ok(())
}

#[tokio::test]
async fn unmanaged_registration_keeps_its_workspace() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let mut blocker = fixture.pool.get().await?;
    let barrier = blocker.transaction().await?;
    let key = format!(
        "checkout-admission:{}:{}",
        fixture.machine,
        path(&fixture.source)?
    );
    barrier
        .query_one(
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
            &[&key],
        )
        .await?;
    let session = tokio::time::timeout(
        Duration::from_secs(5),
        register(&fixture, "source-checkout-hook", &fixture.source),
    )
    .await;
    barrier.rollback().await?;
    let session = session.context("an unmanaged path must bypass checkout admission")??;
    assert_eq!(
        workspace_for(&fixture, session).await?.as_deref(),
        Some(path(&fixture.source)?)
    );
    Ok(())
}

#[tokio::test]
async fn an_expired_hook_session_revives_without_its_retiring_checkout() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let checkout = fixture.checkout(Kind::Worktree, "retiring-revival")?;
    let checkout_id = fixture
        .register_expired(Kind::Worktree, "retiring-revival", &checkout)
        .await?;
    let session = fixture
        .session_in(fixture.machine, &checkout, "expired", 1)
        .await?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE worktrees SET status = 'deleting' WHERE id = $1",
            &[&checkout_id],
        )
        .await?;

    let sink: StatusSink = Arc::new(|_| {});
    let hooks = HookRows::new(&fixture.pool, &sink, None, fixture.machine);
    let (row, changed) = hooks
        .revive_expired_terminal_session_reporting(session, None, true)
        .await?
        .context("the hook still needs its session after retirement begins")?;
    assert!(changed);
    assert_eq!(row.status.as_deref(), Some("active"));
    assert_eq!(workspace_for(&fixture, session).await?, None);
    Ok(())
}

#[tokio::test]
async fn busy_live_hook_registration_keeps_its_session_and_rebinds_after_release() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let checkout = fixture.checkout(Kind::Worktree, "busy-live-hook")?;
    fixture
        .register_expired(Kind::Worktree, "busy-live-hook", &checkout)
        .await?;
    let mut blocker = fixture.pool.get().await?;
    let barrier = blocker.transaction().await?;
    let key = format!(
        "checkout-admission:{}:{}",
        fixture.machine,
        path(&checkout)?
    );
    barrier
        .query_one(
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
            &[&key],
        )
        .await?;

    let observed = tokio::time::timeout(Duration::from_secs(5), async {
        let session = register(&fixture, "busy-live-hook", &checkout).await?;
        Ok::<_, anyhow::Error>((session, workspace_for(&fixture, session).await?))
    })
    .await;
    barrier.rollback().await?;
    let (session, workspace_while_busy) =
        observed.context("live registration exceeded its bound")??;
    let reentered = register(&fixture, "busy-live-hook", &checkout).await?;

    assert_eq!(workspace_while_busy, None);
    assert_eq!(reentered, session);
    assert_eq!(
        workspace_for(&fixture, session).await?.as_deref(),
        Some(path(&checkout)?)
    );
    Ok(())
}

#[tokio::test]
async fn a_superseded_lease_does_not_bind_or_revive_a_managed_hook_session() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let checkout = fixture.checkout(Kind::Worktree, "revoked-registration")?;
    fixture
        .register_expired(Kind::Worktree, "revoked-registration", &checkout)
        .await?;
    let existing = fixture
        .session_in(fixture.machine, &checkout, "expired", 1)
        .await?;
    let capture = fixture.pool.capture_fence();
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
            &[&DEPLOYMENT],
        )
        .await?;
    fixture.pool.revoke_fence();
    fixture.pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));

    capture
        .clone()
        .scope(async {
            let registration = register(&fixture, "revoked-hook", &checkout).await;
            assert!(registration.is_err());
            let sink: StatusSink = Arc::new(|_| {});
            let hooks = HookRows::new(&fixture.pool, &sink, None, fixture.machine);
            let revived = hooks
                .revive_expired_terminal_session_reporting(existing, None, true)
                .await;
            assert!(revived.is_err());
        })
        .await;
    assert!(capture.refused());
    let conn = fixture.pool.get().await?;
    let status: String = conn
        .query_one("SELECT status FROM sessions WHERE id = $1", &[&existing])
        .await?
        .try_get(0)?;
    assert_eq!(status, "expired");
    let new_session = conn
        .query_opt(
            "SELECT id FROM sessions WHERE external_id = 'revoked-hook'",
            &[],
        )
        .await?;
    assert!(new_session.is_none());
    assert!(checkout.is_dir());
    Ok(())
}
