//! The hub half of the revoke: it reads the run's status once and revokes only an ended run.
//!
//! Each test has its own database, cloned for it and dropped after it, so a test may withhold
//! a table or a function from everything in it ([`Hub::withhold`]). A fixture fault returns an error that starts
//! with `FIXTURE`; a row's own failure is a panic at its assertion.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result, ensure};
use gobby_agents::completion_wait::DurableCompletion;
use gobby_agents::run_outcome::get_run_outcome;
use gobby_agents::runs::completion::{CompletionHandoff, ComposedResult};
use gobby_core::postgres_pool::Pool;
use gobby_core::write_fence::WriteFence;
use gobby_runtime::managed::{IssueRequest, ManagedCredential, OwnerKind};
use gobby_runtime::managed_credentials_for_home;
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use tokio::time::{Instant, timeout};
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

use super::{Rereads, attached, recovered, subscribers_database};
use crate::completion_delivery::{
    HubPorts, RevokeFailure, RevokeRun, completion_delivery, hub_pending, hub_ports,
};
use crate::lifecycle::worker_ops::tests::{Answer, rig};

#[cfg(unix)]
#[path = "revoke_hub/lease_recovery.rs"]
mod lease_recovery;

const MACHINE: Uuid = Uuid::from_u128(0x7201);
const PROJECT: Uuid = Uuid::from_u128(0x7202);

/// A migrated hub, a daemon home naming this machine, and the revoke built from both.
///
/// The pool runs as the daemon's runtime role, which may neither read the login bindings nor
/// rename anything. `owner` keeps the role that migrated the database, which may do both.
pub(super) struct Hub {
    database: RunDatabase,
    pool: Arc<Pool>,
    owner: Client,
    home: tempfile::TempDir,
    revoke: RevokeRun,
}

impl Hub {
    pub(super) async fn new() -> Result<Self> {
        Self::build().await.context("FIXTURE: the hub")
    }

    async fn build() -> Result<Self> {
        let (database, pool) = subscribers_database().await?;
        let (owner, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
        tokio::spawn(connection);
        let home = tempfile::tempdir()?;
        std::fs::write(home.path().join("machine_id"), MACHINE.to_string())?;
        let user = Uuid::from_u128(0x7203);
        let client = pool.get().await?;
        client
            .execute(
                "INSERT INTO users (id, email, name, password_hash) \
                 VALUES ($1, 'revoke@completion.test', 'revoke', 'unused')",
                &[&user],
            )
            .await?;
        client
            .execute(
                "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
                &[&MACHINE, &user],
            )
            .await?;
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'completion-revoke')",
                &[&PROJECT],
            )
            .await?;
        drop(client);
        let revoke = hub_ports(&pool, home.path(), Some(database.url())).revoke;
        Ok(Self {
            database,
            pool,
            owner,
            home,
            revoke,
        })
    }

    /// A pending run in its own session, with a login that stands.
    async fn run_with_login(&self) -> Result<ManagedCredential> {
        let (run, session) = (Uuid::new_v4(), Uuid::new_v4());
        self.seed_run(run, session)
            .await
            .context("FIXTURE: the run's rows")?;
        let issuer = managed_credentials_for_home(
            Arc::clone(&self.pool),
            self.database.url().to_owned(),
            MACHINE,
            self.home.path(),
        );
        let login = issuer
            .issue(IssueRequest {
                managed_execution_id: run,
                owner_kind: OwnerKind::AgentRun,
                session_id: session,
                agent_run_id: Some(run),
                expires_at: SystemTime::now() + Duration::from_secs(1800),
                requested_project_path: None,
            })
            .await
            .context("FIXTURE: the run's login was not issued")?;
        let stands = self
            .login_stands(&login)
            .await
            .context("FIXTURE: the issued login could not be read")?;
        ensure!(
            stands && login.bootstrap_path.exists(),
            "FIXTURE: the issued login does not stand"
        );
        Ok(login)
    }

    async fn seed_run(&self, run: Uuid, session: Uuid) -> Result<()> {
        let client = self.pool.get().await?;
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id) \
                 VALUES ($1, $2, $3, 'completion-revoke-test', $4)",
                &[&session, &session.to_string(), &MACHINE, &PROJECT],
            )
            .await?;
        client
            .execute(
                "INSERT INTO agent_runs (id, parent_session_id, machine_id, provider, prompt) \
                 VALUES ($1, $2, $3, 'completion-revoke-test', 'completion revoke test')",
                &[&run, &session, &MACHINE],
            )
            .await?;
        client
            .execute(
                "UPDATE sessions SET agent_run_id = $1 WHERE id = $2",
                &[&run, &session],
            )
            .await?;
        Ok(())
    }

    async fn set_status(&self, run: Uuid, status: &str) -> Result<()> {
        let updated = self
            .pool
            .get()
            .await?
            .execute(
                "UPDATE agent_runs SET status = $2, updated_at = now() WHERE id = $1",
                &[&run, &status],
            )
            .await
            .context("FIXTURE: the run's status")?;
        ensure!(updated == 1, "FIXTURE: no run took the status");
        Ok(())
    }

    pub(super) async fn seed_completion(
        &self,
        run: Uuid,
        parent: Uuid,
        metadata: Value,
    ) -> Result<()> {
        self.seed_run(run, parent).await?;
        let client = self.pool.get().await?;
        client
            .execute(
                "UPDATE agent_runs SET status = 'success', resume_metadata_json = $2 WHERE id = $1",
                &[&run, &metadata],
            )
            .await?;
        client
            .execute(
                "INSERT INTO completion_subscribers (completion_id, session_id) VALUES ($1, $2)",
                &[&run, &parent],
            )
            .await?;
        Ok(())
    }

    pub(super) fn pending(&self) -> crate::completion_delivery::PendingRead {
        hub_pending(Arc::clone(&self.pool))
    }

    /// Renames one object of this test's own database, so nothing in it finds the object. A
    /// rehearsal hub hands out its one shared database without a name, and is refused.
    async fn withhold(&self, rename: &str) -> Result<()> {
        ensure!(
            self.database.name().is_some(),
            "FIXTURE: this database is not the test's own"
        );
        self.owner
            .batch_execute(rename)
            .await
            .context("FIXTURE: the test role may not rename the object")
    }

    /// Whether the login still stands: its binding is live and its role may log in.
    async fn login_stands(&self, login: &ManagedCredential) -> Result<bool> {
        let live: i64 = self
            .owner
            .query_one(
                "SELECT count(*) FROM gobby_agent_auth.principal_bindings \
                 WHERE managed_execution_id = $1 AND revoked_at IS NULL",
                &[&login.managed_execution_id],
            )
            .await?
            .try_get(0)?;
        let role: bool = self
            .owner
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = $1 AND rolcanlogin)",
                &[&login.role_name],
            )
            .await?
            .try_get(0)?;
        ensure!((live == 1) == role, "the binding and the role disagree");
        Ok(role)
    }
}

fn retry_record(login: &ManagedCredential) -> PathBuf {
    login.bootstrap_path.with_file_name("revocation-retry.json")
}

#[tokio::test]
async fn a_refused_composed_completion_keeps_its_durable_result_and_subscriber() -> Result<()> {
    let hub = Hub::new().await?;
    let (run, parent) = (Uuid::new_v4(), Uuid::new_v4());
    let result = ComposedResult {
        status: "success".to_owned(),
        run_id: run,
        dirty_paths: Some(vec![]),
        terminal_reason: None,
        incomplete_step: None,
        remediation: None,
        signoff_message: Some("The durable result is ready.".to_owned()),
        error: None,
    };
    let expected = result.to_value();
    hub.seed_completion(run, parent, json!({"completion": expected}))
        .await?;
    let pending = hub.pending();
    assert_eq!(pending(run).await, Ok(1));
    let fence = WriteFence::new("composed-fixture", 1);
    hub.pool.rebind_fence(fence.clone());

    let worker = rig([
        Answer::Held(json!("hold")),
        Answer::Reply(json!("barrier")),
        Answer::Reply(json!("barrier")),
    ]);
    let ops = attached(&worker);
    let ports = HubPorts {
        pending: Arc::clone(&pending),
        pool: Some(Arc::clone(&hub.pool)),
        ..Rereads::default().read()
    };
    let (delivery, stop) = completion_delivery(ops.clone(), ports, recovered());
    let holder = worker.ops.invoke(
        "fixture.hold",
        json!({}),
        Instant::now() + Duration::from_secs(30),
    );
    tokio::pin!(holder);
    tokio::select! {
        _ = &mut holder => anyhow::bail!("FIXTURE: holder did not hold"),
        () = wait_for_completion_test(|| worker.worker.ops() == ["fixture.hold"]) => {}
    }
    assert_eq!(
        delivery
            .deliver_completion(CompletionHandoff::Composed {
                run_id: run,
                result: Some(result),
                message: "Agent completed".to_owned(),
            })
            .await,
        Ok(())
    );
    tokio::select! {
        _ = &mut holder => anyhow::bail!("FIXTURE: holder timed out"),
        () = wait_for_completion_test(|| worker.queued_requests() == 1) => {}
    }
    fence.mark_lost();
    worker.worker.release();
    assert_eq!(holder.await, Ok(json!("hold")));
    assert_eq!(
        ops.invoke(
            "fixture.barrier",
            json!({}),
            Instant::now() + Duration::from_secs(3)
        )
        .await,
        Ok(json!("barrier"))
    );
    stop.stop().await;

    assert_eq!(
        pending(run).await,
        Ok(1),
        "subscriber awaits recovery acknowledgement"
    );
    assert_eq!(
        get_run_outcome(&hub.pool, run).await?,
        DurableCompletion::Settled(expected)
    );
    assert_eq!(
        worker.worker.ops(),
        ["fixture.hold", "fixture.barrier"],
        "stale Composed handoff was written"
    );
    Ok(())
}

async fn wait_for_completion_test(mut ready: impl FnMut() -> bool) {
    timeout(Duration::from_secs(5), async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("fixture task reached the expected worker state");
}

/// Row 6. Each ended status revokes the login and its bootstrap file.
#[tokio::test]
async fn an_ended_run_loses_its_login() -> Result<()> {
    let hub = Hub::new().await?;
    for status in ["success", "error", "timeout", "cancelled"] {
        let login = hub.run_with_login().await?;
        hub.set_status(login.managed_execution_id, status).await?;

        let revoked = (hub.revoke)(login.managed_execution_id).await;
        assert_eq!(revoked, Ok(()), "{status}");
        assert!(!hub.login_stands(&login).await?, "{status}");
        assert!(!login.bootstrap_path.exists(), "{status}");
        assert!(!retry_record(&login).exists(), "{status}");
    }
    Ok(())
}

/// Row 6. A revoke the hub refuses leaves a retry record that names how the run ended.
#[tokio::test]
async fn an_unfinished_revoke_records_how_the_run_ended() -> Result<()> {
    let hub = Hub::new().await?;
    let login = hub.run_with_login().await?;
    hub.set_status(login.managed_execution_id, "timeout")
        .await?;
    hub.withhold(
        "ALTER FUNCTION gobby_agent_auth.revoke_principal(uuid, integer) \
         RENAME TO revoke_principal_withheld",
    )
    .await?;

    assert_eq!(
        (hub.revoke)(login.managed_execution_id).await,
        Err(RevokeFailure::Incomplete("DatabaseError".to_owned()))
    );
    let record: Value = serde_json::from_slice(&std::fs::read(retry_record(&login))?)?;
    assert_eq!(record["reason"], "agent-run-timeout");
    Ok(())
}

/// Row 7. A run that has not ended keeps its login, and a missing run is refused alike.
#[tokio::test]
async fn an_active_run_keeps_its_login() -> Result<()> {
    let hub = Hub::new().await?;
    let login = hub.run_with_login().await?;
    for status in ["pending", "running"] {
        hub.set_status(login.managed_execution_id, status).await?;
        assert_eq!(
            (hub.revoke)(login.managed_execution_id).await,
            Err(RevokeFailure::NotEnded),
            "{status}"
        );
        assert!(hub.login_stands(&login).await?, "{status}");
        assert!(login.bootstrap_path.exists(), "{status}");
    }
    assert_eq!(
        (hub.revoke)(Uuid::from_u128(0x7299)).await,
        Err(RevokeFailure::NotEnded)
    );
    Ok(())
}

/// Row 8. The same run twice ends in the same state, with no retry record.
#[tokio::test]
async fn a_second_revoke_changes_nothing() -> Result<()> {
    let hub = Hub::new().await?;
    let login = hub.run_with_login().await?;
    hub.set_status(login.managed_execution_id, "error").await?;

    for attempt in 1..=2 {
        let revoked = (hub.revoke)(login.managed_execution_id).await;
        assert_eq!(revoked, Ok(()), "attempt {attempt}");
        assert!(!hub.login_stands(&login).await?, "attempt {attempt}");
        assert!(!retry_record(&login).exists(), "attempt {attempt}");
    }
    Ok(())
}

/// Row 4. A status that cannot be read revokes nothing, even for an ended run.
#[tokio::test]
async fn an_unread_status_revokes_nothing() -> Result<()> {
    let hub = Hub::new().await?;
    let login = hub.run_with_login().await?;
    hub.set_status(login.managed_execution_id, "error").await?;
    hub.withhold("ALTER TABLE agent_runs RENAME TO agent_runs_withheld")
        .await?;

    assert_eq!(
        (hub.revoke)(login.managed_execution_id).await,
        Err(RevokeFailure::StatusUnread)
    );
    assert!(hub.login_stands(&login).await?);
    assert!(login.bootstrap_path.exists());
    assert!(!retry_record(&login).exists());
    Ok(())
}
