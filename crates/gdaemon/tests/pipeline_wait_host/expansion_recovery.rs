use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use gobby_agents::messaging::{Mailbox, Message, WakeDispatcher, WakeOutcome};
use gobby_ai::AiState;
use gobby_ai::config::SecretSource;
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_ai::llm::TextGenerationService;
use gobby_core::route_family::BoxFut;
use gobby_core::{domain_error::DomainError, family::FamilyContext};
use gobby_daemon::expansion_compile::ExpansionCompiler;
use gobby_daemon::expansion_runtime::{ExpansionRuntime, ExpansionRuntimeError, StartExpansion};
use gobby_plans::document::decode_plan;
use gobby_plans::expansion::{ContractManifest, prepare_contract_manifest};
use gobby_plans::expansion_runs::ExpansionStatus;
use gobby_runtime::secrets::SecretError;
use gobby_tasks::expansion::apply_run;
use sha2::{Digest, Sha256};
use tokio::sync::{Notify, watch};

use super::*;

#[path = "expansion_recovery/cancel_receipt.rs"]
mod cancel_receipt;
#[path = "expansion_recovery/preflight.rs"]
mod preflight;
#[path = "expansion_recovery/tools.rs"]
mod tools;

#[path = "expansion_recovery/compile_logs.rs"]
mod compile_logs;
#[path = "expansion_recovery/model_context.rs"]
mod model_context;

const PLAN_ID: &str = "task-1-synthetic";
const PLAN_PATH: &str = ".gobby/plans/task-1-synthetic.md";
const ORIGINAL: &str = "> **Plan ID:** task-1-synthetic\n\n\
    ## P1 Phase\n`kind: framing`\n\n\
    ### 1.1 Work [category: docs]\n`kind: deliverable`\n\n\
    Target: `docs/synthetic.md`\n\nBody.\n\n**Acceptance:**\n\
    - 1.1.1 — Docs exist. file: `docs/synthetic.md`\n";

struct NoProvider;

impl AiHost for NoProvider {
    fn send(&self, _request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        panic!("prepared recovery must not send provider traffic");
    }

    fn run(
        &self,
        _argv: &[&str],
        _timeout: Duration,
    ) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("prepared recovery must not start a provider process");
    }

    fn which(&self, _name: &str) -> Option<PathBuf> {
        None
    }

    fn jitter(&self, low: f64, _high: f64) -> f64 {
        low
    }
}

impl SecretSource for NoProvider {
    fn open_sealed<'a>(
        &'a self,
        _token: &'a str,
        _aad: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        panic!("prepared recovery must not open secrets");
    }

    fn secret<'a>(&'a self, _name: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        panic!("prepared recovery must not resolve provider credentials");
    }
}

fn compiler(pool: Arc<Pool>) -> ExpansionCompiler {
    let (_, config) = watch::channel(None);
    let ai = AiState::new(config, Arc::new(NoProvider), Arc::new(NoProvider));
    ExpansionCompiler::new(
        pool,
        Arc::new(TextGenerationService::new(ai)),
        FamilyContext::unconfigured().config_publisher(),
        MACHINE,
    )
}

#[derive(Default)]
struct DeclineWake(Notify);

impl WakeDispatcher for DeclineWake {
    fn dispatch<'a>(
        &'a self,
        messages: &'a [Message],
    ) -> BoxFut<'a, Result<Vec<WakeOutcome>, DomainError>> {
        Box::pin(async move {
            self.0.notify_one();
            Ok(messages
                .iter()
                .map(|message| WakeOutcome {
                    message_id: message.id,
                    session_id: message.to_session,
                    delivered: false,
                    details: json!({}),
                })
                .collect())
        })
    }
}

fn runtime(
    pool: &Arc<Pool>,
    waiter: &Arc<CompletionWaiter>,
) -> (ExpansionRuntime, Arc<DeclineWake>) {
    let wake = Arc::new(DeclineWake::default());
    let mailbox = Mailbox::new(Arc::clone(pool), wake.clone());
    let service = ExpansionRuntime::new(
        Arc::clone(pool),
        compiler(Arc::clone(pool)),
        Arc::clone(waiter),
        Arc::new(mailbox),
    );
    (service, wake)
}

fn notice_count(fixture: &Fixture, run: Uuid) -> i64 {
    notices_for(fixture, FIRST, run)
}

fn notices_for(fixture: &Fixture, session: Uuid, run: Uuid) -> i64 {
    fixture.query(
        "SELECT count(*) FROM inter_session_messages
         WHERE to_session = $1 AND message_type = 'completion_notification'
           AND metadata_json ->> 'completion_id' = $2",
        &[&session, &run.to_string()],
    )[0]
    .get(0)
}

fn control_pool(fixture: &Fixture) -> Result<Pool> {
    Ok(Pool::build(
        fixture._database.url(),
        PoolSettings {
            application_name: "gobby-gdaemon-expansion-test-control".into(),
            max_size: 3,
            acquire_timeout: Duration::from_secs(5),
        },
    )?)
}

fn seed_checkout(fixture: &Fixture, root: &Path) -> Result<(Uuid, String)> {
    let root = root.canonicalize()?;
    fs::create_dir_all(root.join(".gobby/plans"))?;
    fs::write(
        root.join(".gobby/project.json"),
        json!({"id": PROJECT}).to_string(),
    )?;
    fs::write(root.join(PLAN_PATH), ORIGINAL)?;
    let root_text = root.to_str().context("fixture root must be UTF-8")?;
    fixture.query(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1, $2, $3)",
        &[&MACHINE, &PROJECT, &root_text],
    );
    fixture.query(
        "INSERT INTO code_indexed_projects (id) VALUES ($1)",
        &[&PROJECT],
    );
    fixture.query(
        "INSERT INTO code_indexed_project_states (machine_id, project_id, root_path)
         VALUES ($1, $2, $3)",
        &[&MACHINE, &PROJECT, &root_text],
    );
    let registry_id = Uuid::new_v4();
    let original_hash = decode_plan(ORIGINAL.as_bytes())?.source_hash;
    fixture.query(
        "INSERT INTO plans (id, project_id, plan_id, plan_path, plan_hash, plan_kind, state, root_task_ref)
         VALUES ($1, $2, $3, $4, $5, 'implementation', 'active', '1')",
        &[&registry_id, &PROJECT, &PLAN_ID, &PLAN_PATH, &original_hash],
    );
    Ok((registry_id, original_hash))
}

fn seed_prepared(fixture: &Fixture, run_id: Uuid, root: &Path) -> Result<()> {
    let (registry_id, original_hash) = seed_checkout(fixture, root)?;
    let root = root.canonicalize()?;
    let ContractManifest::Synthesized(candidate) =
        prepare_contract_manifest(Path::new(PLAN_PATH), ORIGINAL.as_bytes(), None)
            .map_err(anyhow::Error::msg)?
    else {
        anyhow::bail!("fixture needs synthesized coverage");
    };
    let checkpoint = json!({
        "compile_prepare": {
            "registry_id": registry_id,
            "plan_path": PLAN_PATH,
            "original_hash": original_hash,
            "candidate": String::from_utf8(candidate)?,
            "compiled_spec": {"tasks": [{"id": "1.1", "title": "Write docs"}]},
            "compile_validation": {"valid": true, "errors": []},
            "expansion_qa": {"check_0": {"passed": true}},
            "checkout": {
                "kind": "primary",
                "root_digest": format!("{:x}", Sha256::digest(root.as_os_str().as_encoded_bytes()))
            }
        }
    });
    fixture.query(
        "UPDATE expansion_runs SET input_source = 'plan', plan_file = $2, checkpoints_json = $3
         WHERE id = $1",
        &[&run_id, &PLAN_PATH, &checkpoint],
    );
    Ok(())
}

#[test]
fn committed_prepare_without_a_notification_settles_a_fresh_waiter() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    let id = run(&fixture, "running", 60, false);
    seed_prepared(&fixture, id, checkout.path())?;
    let pool = pool(&fixture);
    let compiler = compiler(Arc::clone(&pool));
    fixture.run(async {
        let recovered = compiler
            .recover_prepared(id, pool.capture_fence())
            .await?
            .context("the first process must commit the prepared row")?;
        assert_eq!(recovered.previous_status, ExpansionStatus::Running);
        assert_eq!(recovered.run.status, ExpansionStatus::Compiled);
        let expected = recovered.run.completion().context("compile-only result")?;

        // Simulate losing the process after the commit and before waiter delivery.
        assert!(
            compiler
                .recover_prepared(id, pool.capture_fence())
                .await?
                .is_none()
        );
        let waiter = CompletionWaiter::default();
        let reads = CompletionReads::native(pool);
        let actual = waiter.wait(id, Some(Duration::from_secs(2)), &reads).await;
        assert_eq!(actual, Ok(expected));
        Ok(())
    })
}

#[test]
fn startup_abandons_a_cancelled_prepare_without_writing_or_notifying() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    let id = run(&fixture, "cancelled", 60, false);
    seed_prepared(&fixture, id, checkout.path())?;
    let pool = pool(&fixture);
    let compiler = compiler(Arc::clone(&pool));
    let waiter = Arc::new(CompletionWaiter::default());
    let cleanup = ExpansionCleanup::new(Arc::clone(&pool), Arc::clone(&waiter));
    let reads = CompletionReads::native(pool);

    fixture.run(async {
        let pending = Reads(Ok(DurableCompletion::Pending));
        let mut notice = std::pin::pin!(waiter.wait(id, None, &pending));
        assert_pending(notice.as_mut());

        cleanup.recover_and_run(&compiler).await?;

        let Ok(DurableCompletion::Settled(outcome)) = reads.read(id).await else {
            anyhow::bail!("the cancelled run must stay settled");
        };
        assert_eq!(outcome["status"], "cancelled");
        assert!(
            outcome["run"]["checkpoints"]
                .get("compile_prepare")
                .is_none()
        );
        assert_pending(notice.as_mut());
        Ok::<_, anyhow::Error>(())
    })?;
    assert_eq!(
        fs::read(checkout.path().join(PLAN_PATH))?,
        ORIGINAL.as_bytes()
    );
    assert!(!checkout.path().join(".gobby/plans/coverage").exists());
    Ok(())
}

#[test]
fn startup_recovers_other_prepares_after_a_checkout_disappears() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    let id = run(&fixture, "running", 60, false);
    seed_prepared(&fixture, id, checkout.path())?;
    let missing_id = Uuid::from_u128(0x187);
    let missing_task = Uuid::new_v4();
    fixture.query(
        "INSERT INTO tasks (id, project_id, title, seq_num) VALUES ($1, $2, 'Other expansion', 1)",
        &[&missing_task, &OTHER_PROJECT],
    );
    fixture.query(
        "INSERT INTO expansion_runs (id, parent_task_id, project_id, status, input_source,
                                     plan_file, checkpoints_json, created_at, updated_at)
         SELECT $1, $2, $3, status, input_source, plan_file, checkpoints_json,
                created_at - interval '1 minute', updated_at
         FROM expansion_runs WHERE id = $4",
        &[&missing_id, &missing_task, &OTHER_PROJECT, &id],
    );
    let pool = pool(&fixture);
    let compiler = compiler(Arc::clone(&pool));
    let waiter = Arc::new(CompletionWaiter::default());
    let cleanup = ExpansionCleanup::new(Arc::clone(&pool), Arc::clone(&waiter));
    let reads = CompletionReads::native(pool);

    fixture.run(async {
        let pending = Reads(Ok(DurableCompletion::Pending));
        let mut notice = std::pin::pin!(waiter.wait(id, Some(Duration::from_secs(2)), &pending));
        assert_pending(notice.as_mut());

        cleanup.recover_and_run(&compiler).await?;

        let live = notice.await.expect("other prepare must still notify");
        assert_eq!(live["status"], "compiled");
        assert_eq!(reads.read(id).await, Ok(DurableCompletion::Settled(live)));
        assert_eq!(reads.read(missing_id).await, Ok(DurableCompletion::Pending));
        Ok::<_, anyhow::Error>(())
    })?;
    let rows = fixture.query(
        "SELECT checkpoints_json ? 'compile_prepare' FROM expansion_runs WHERE id = $1",
        &[&missing_id],
    );
    assert!(rows[0].get::<_, bool>(0));
    Ok(())
}

/// Ruling 50: the caller's project refuses nothing.
#[test]
fn foreign_session_resumes_a_prepared_run() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    let id = run(&fixture, "running", 60, false);
    seed_prepared(&fixture, id, checkout.path())?;
    fixture.query(
        "UPDATE sessions SET project_id = $1 WHERE id = $2",
        &[&OTHER_PROJECT, &SECOND],
    );
    let pool = pool(&fixture);
    let (runtime, _) = runtime(&pool, &Arc::new(CompletionWaiter::default()));

    let resumed = fixture
        .run(runtime.resume(SECOND, id))
        .expect("ruling 50 serves the session of another project");
    assert_eq!(resumed.status, ExpansionStatus::Compiled);
    assert_eq!(row(&fixture, id).0, "compiled");
    let rows = fixture.query(
        "SELECT checkpoints_json ? 'compile_prepare' FROM expansion_runs WHERE id = $1",
        &[&id],
    );
    assert!(!rows[0].get::<_, bool>(0));
    Ok(())
}

fn start_request(plan_file: Option<&str>, auto_apply: bool) -> StartExpansion {
    StartExpansion {
        parent_task_id: ROOT,
        plan_file: plan_file.map(str::to_owned),
        auto_apply,
        subscribe_caller: true,
        force_new: false,
        provider: None,
        model: None,
    }
}

/// Ruling 50: the run belongs to the task's project, and its session stays the real caller.
#[test]
fn foreign_session_starts_an_expansion_on_another_projects_task() {
    let fixture = fixture();
    fixture.query(
        "UPDATE sessions SET project_id = $1 WHERE id = $2",
        &[&OTHER_PROJECT, &SECOND],
    );
    let pool = pool(&fixture);
    let (runtime, _) = runtime(&pool, &Arc::new(CompletionWaiter::default()));

    let started = fixture
        .run(runtime.start(SECOND, start_request(None, false)))
        .expect("ruling 50 serves the session of another project");

    assert_eq!(started.project_id, PROJECT);
    assert_eq!(started.triggering_session_id, Some(SECOND));
    let subscribed = fixture.query(
        "SELECT session_id FROM completion_subscribers WHERE completion_id = $1",
        &[&started.id],
    );
    assert_eq!(subscribed.len(), 1);
    assert_eq!(subscribed[0].get::<_, Uuid>(0), SECOND);
}

/// Ruling 50: the caller's project refuses nothing.
#[test]
fn foreign_session_cancels_a_prepared_run() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    let id = run(&fixture, "running", 60, false);
    seed_prepared(&fixture, id, checkout.path())?;
    fixture.query(
        "UPDATE sessions SET project_id = $1 WHERE id = $2",
        &[&OTHER_PROJECT, &SECOND],
    );
    let pool = pool(&fixture);
    let (runtime, _) = runtime(&pool, &Arc::new(CompletionWaiter::default()));

    let cancelled = fixture
        .run(runtime.cancel(id))
        .expect("ruling 50 serves the session of another project");

    assert_eq!(cancelled.status, ExpansionStatus::Cancelled);
    assert_eq!(row(&fixture, id).0, "cancelled");
    assert_eq!(
        fs::read_to_string(checkout.path().join(PLAN_PATH))?,
        ORIGINAL
    );
    Ok(())
}

#[test]
fn immediate_contract_expansion_subscribes_before_compiling_and_applies() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    seed_checkout(&fixture, checkout.path())?;
    // Record the pre-worker ordering inside the database, not by timing the caller.
    fixture.sql(
        "CREATE FUNCTION check_expansion_subscription() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           IF NEW.status = 'running'
              AND NOT EXISTS (SELECT 1 FROM completion_subscribers WHERE completion_id = NEW.id)
           THEN RAISE EXCEPTION 'expansion worker reached running before subscription'; END IF;
           RETURN NEW;
         END $$;
         CREATE TRIGGER check_expansion_subscription BEFORE INSERT OR UPDATE ON expansion_runs
         FOR EACH ROW EXECUTE FUNCTION check_expansion_subscription();",
    );
    let pool = pool(&fixture);
    let waiter = Arc::new(CompletionWaiter::default());
    let (runtime, _) = runtime(&pool, &waiter);
    let reads = CompletionReads::native(pool);

    fixture.run(async {
        let accepted = runtime
            .start(FIRST, start_request(Some(PLAN_PATH), true))
            .await
            .expect("the session can start a contract expansion");
        let result = waiter
            .wait(accepted.id, Some(Duration::from_secs(10)), &reads)
            .await
            .expect("accepted contract expansion must settle");
        assert_eq!(result["status"], "completed");
        assert_eq!(
            reads.read(accepted.id).await,
            Ok(DurableCompletion::Settled(result))
        );
        Ok::<_, anyhow::Error>(())
    })?;
    let children = fixture.query("SELECT id FROM tasks WHERE parent_task_id = $1", &[&ROOT]);
    assert_eq!(children.len(), 1);
    Ok(())
}

#[test]
fn model_expansion_without_guarded_context_fails_once_without_provider_io() -> Result<()> {
    let fixture = fixture();
    let pool = pool(&fixture);
    let waiter = Arc::new(CompletionWaiter::default());
    let (runtime, wake) = runtime(&pool, &waiter);
    let reads = CompletionReads::native(pool);

    let id = fixture.run(async {
        let accepted = runtime
            .start(FIRST, start_request(None, true))
            .await
            .expect("the session can start a model-backed run");
        let live = waiter
            .wait(accepted.id, Some(Duration::from_secs(10)), &reads)
            .await
            .expect("model refusal must settle");
        assert_eq!(live["status"], "failed");
        assert_eq!(
            live["error"],
            "model-backed expansion requires guarded repository context"
        );
        assert!(live["run"]["checkpoints"].get("compile_prepare").is_none());
        let durable = CompletionWaiter::default()
            .wait(accepted.id, Some(Duration::from_secs(2)), &reads)
            .await;
        assert_eq!(durable, Ok(live));
        timeout(Duration::from_secs(2), wake.0.notified()).await?;
        Ok::<_, anyhow::Error>(accepted.id)
    })?;
    assert_eq!(notice_count(&fixture, id), 1);
    assert!(
        fixture
            .query("SELECT id FROM tasks WHERE parent_task_id = $1", &[&ROOT])
            .is_empty()
    );
    assert!(fixture.query("SELECT id FROM plans", &[]).is_empty());
    Ok(())
}

#[test]
fn exhausted_prepare_checkout_busy_settles_once_without_a_checkpoint() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    seed_checkout(&fixture, checkout.path())?;
    let pool = pool(&fixture);
    let waiter = Arc::new(CompletionWaiter::default());
    let (runtime, wake) = runtime(&pool, &waiter);
    let reads = CompletionReads::native(Arc::clone(&pool));
    let controls = control_pool(&fixture)?;

    let id = fixture.run(async {
        let mut client = controls.get().await?;
        let lock = client.transaction().await?;
        lock.query_one(
            "SELECT project_id FROM project_checkouts WHERE project_id = $1 AND machine_id = $2
             FOR UPDATE",
            &[&PROJECT, &MACHINE],
        )
        .await?;
        let accepted = runtime
            .start(FIRST, start_request(Some(PLAN_PATH), false))
            .await
            .expect("checkout contention at prepare must follow admission");
        // The compiler's eight-second prepare WRITE_TIMEOUT ends its retries. The waiter
        // timeout is only a test bound for a missing settlement.
        let live = waiter
            .wait(accepted.id, Some(Duration::from_secs(15)), &reads)
            .await
            .expect("exhausted prepare must settle");
        lock.rollback().await?;
        assert_eq!(live["status"], "failed");
        assert_eq!(
            live["error"],
            "prepared checkout registration is busy; retry expansion"
        );
        assert!(live["run"]["checkpoints"].get("compile_prepare").is_none());
        assert_eq!(
            reads.read(accepted.id).await,
            Ok(DurableCompletion::Settled(live))
        );
        timeout(Duration::from_secs(2), wake.0.notified()).await?;
        Ok::<_, anyhow::Error>(accepted.id)
    })?;
    assert_eq!(notice_count(&fixture, id), 1);

    assert_eq!(
        fs::read_to_string(checkout.path().join(PLAN_PATH))?,
        ORIGINAL
    );
    assert!(!checkout.path().join(".gobby/plans/coverage").exists());
    Ok(())
}

#[test]
fn resumed_compile_only_run_stays_applicable_without_a_second_settlement() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    seed_checkout(&fixture, checkout.path())?;
    let pool = pool(&fixture);
    let waiter = Arc::new(CompletionWaiter::default());
    let (runtime, wake) = runtime(&pool, &waiter);
    let reads = CompletionReads::native(Arc::clone(&pool));

    let id = fixture.run(async {
        let accepted = runtime
            .start(FIRST, start_request(Some(PLAN_PATH), false))
            .await
            .expect("the session can start a compile-only expansion");
        let live = waiter
            .wait(accepted.id, Some(Duration::from_secs(10)), &reads)
            .await
            .expect("compile-only run must settle");
        assert_eq!(live["status"], "compiled");
        assert_eq!(
            reads.read(accepted.id).await,
            Ok(DurableCompletion::Settled(live))
        );
        timeout(Duration::from_secs(2), wake.0.notified()).await?;
        let pending = Reads(Ok(DurableCompletion::Pending));
        let mut duplicate = std::pin::pin!(waiter.wait(accepted.id, None, &pending));
        assert_pending(duplicate.as_mut());

        let resumed = runtime.resume(FIRST, accepted.id).await?;
        assert_eq!(resumed.status, ExpansionStatus::Compiled);
        apply_run(&pool, accepted.id, Some(FIRST)).await?;
        let cancelled = runtime.cancel(accepted.id).await?;
        assert_eq!(cancelled.status, ExpansionStatus::Completed);
        assert_pending(duplicate.as_mut());
        Ok::<_, anyhow::Error>(accepted.id)
    })?;
    assert_eq!(notice_count(&fixture, id), 1);
    Ok(())
}

#[test]
fn cancellation_of_unowned_running_prepare_wins_and_resume_only_cleans_up() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    let id = run(&fixture, "running", 60, false);
    seed_prepared(&fixture, id, checkout.path())?;
    let pool = pool(&fixture);
    let waiter = Arc::new(CompletionWaiter::default());
    let (runtime, _) = runtime(&pool, &waiter);

    fixture.run(async {
        let pending = Reads(Ok(DurableCompletion::Pending));
        let mut wait = std::pin::pin!(waiter.wait(id, Some(Duration::from_secs(2)), &pending));
        assert_pending(wait.as_mut());

        assert_eq!(
            runtime.cancel(id).await.expect("cancel is admitted").status,
            ExpansionStatus::Cancelled
        );
        assert_eq!(
            wait.await.expect("cancel must settle the waiter")["status"],
            "cancelled"
        );

        let mut duplicate = std::pin::pin!(waiter.wait(id, None, &pending));
        assert_pending(duplicate.as_mut());
        let resumed = runtime.resume(FIRST, id).await?;
        assert_eq!(resumed.status, ExpansionStatus::Cancelled);
        assert!(
            resumed
                .checkpoints
                .as_ref()
                .and_then(|data| data.get("compile_prepare"))
                .is_none()
        );
        assert_pending(duplicate.as_mut());
        Ok::<_, anyhow::Error>(())
    })?;
    assert_eq!(
        fs::read_to_string(checkout.path().join(PLAN_PATH))?,
        ORIGINAL
    );
    assert!(!checkout.path().join(".gobby/plans/coverage").exists());
    Ok(())
}

#[test]
fn revoked_expansion_lease_refuses_start_and_cancel_without_writes() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    let id = run(&fixture, "running", 60, false);
    seed_prepared(&fixture, id, checkout.path())?;
    let pool = pool(&fixture);
    let (runtime, _) = runtime(&pool, &Arc::new(CompletionWaiter::default()));
    let state = || {
        fixture.query(
            "SELECT jsonb_build_array(status, checkpoints_json) FROM expansion_runs WHERE id = $1",
            &[&id],
        )[0]
        .get::<_, Value>(0)
    };
    let before = state();
    pool.revoke_fence();

    let mut request = start_request(Some(PLAN_PATH), false);
    request.force_new = true;
    let start = fixture.run(runtime.start(FIRST, request));
    let cancel = fixture.run(runtime.cancel(id));

    assert!(matches!(
        start,
        Err(ExpansionRuntimeError::LeaseUnavailable)
    ));
    assert!(matches!(
        cancel,
        Err(ExpansionRuntimeError::LeaseUnavailable)
    ));
    assert_eq!(state(), before);
    assert_eq!(fixture.query("SELECT id FROM expansion_runs", &[]).len(), 1);
    assert!(
        fixture
            .query("SELECT completion_id FROM completion_subscribers", &[])
            .is_empty()
    );
    assert_eq!(
        fs::read_to_string(checkout.path().join(PLAN_PATH))?,
        ORIGINAL
    );
    Ok(())
}

#[test]
fn lease_loss_before_prepare_leaves_the_run_for_the_successor() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    seed_checkout(&fixture, checkout.path())?;
    let pool = pool(&fixture);
    let (runtime, wake) = runtime(&pool, &Arc::new(CompletionWaiter::default()));
    let controls = control_pool(&fixture)?;
    let id = fixture.run(async {
        let mut client = controls.get().await?;
        let lock = client.transaction().await?;
        lock.query_one(
            "SELECT project_id FROM project_checkouts WHERE machine_id = $1 AND project_id = $2
             FOR UPDATE",
            &[&MACHINE, &PROJECT],
        )
        .await?;
        let accepted = runtime
            .start(FIRST, start_request(Some(PLAN_PATH), true))
            .await
            .expect("the lease admits the run before it is revoked");
        timeout(Duration::from_secs(2), async {
            let observer = controls.get().await?;
            loop {
                let row = observer
                    .query_one(
                        "SELECT status FROM expansion_runs WHERE id = $1",
                        &[&accepted.id],
                    )
                    .await?;
                if row.get::<_, &str>(0) == "running" {
                    break;
                }
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("worker enters running while prepare is blocked")??;

        pool.revoke_fence();
        lock.rollback().await?;

        assert!(
            timeout(Duration::from_secs(2), wake.0.notified())
                .await
                .is_err()
        );
        Ok::<_, anyhow::Error>(accepted.id)
    })?;
    assert_eq!(row(&fixture, id), ("running".into(), None, false));
    assert_eq!(notice_count(&fixture, id), 0);
    assert!(
        fixture
            .query("SELECT id FROM tasks WHERE parent_task_id = $1", &[&ROOT])
            .is_empty()
    );
    assert_eq!(
        fs::read_to_string(checkout.path().join(PLAN_PATH))?,
        ORIGINAL
    );
    assert!(!checkout.path().join(".gobby/plans/coverage").exists());
    Ok(())
}

fn observed_workers_for_duplicate_starts(concurrent: bool) -> Result<usize> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    seed_checkout(&fixture, checkout.path())?;
    fixture.sql(
        "CREATE TABLE expansion_worker_entries (run_id uuid NOT NULL);
         CREATE FUNCTION witness_expansion_worker() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           IF NEW.status = 'running' THEN
             INSERT INTO expansion_worker_entries VALUES (NEW.id);
           END IF;
           RETURN NEW;
         END $$;
         CREATE TRIGGER witness_expansion_worker AFTER UPDATE OF status ON expansion_runs
         FOR EACH ROW EXECUTE FUNCTION witness_expansion_worker();",
    );
    let pool = pool(&fixture);
    let waiter = Arc::new(CompletionWaiter::default());
    let (runtime, wake) = runtime(&pool, &waiter);
    let reads = CompletionReads::native(Arc::clone(&pool));
    let controls = control_pool(&fixture)?;

    let id = fixture.run(async {
        let mut client = controls.get().await?;
        let lock = client.transaction().await?;
        lock.query_one(
            "SELECT project_id FROM project_checkouts WHERE machine_id = $1 AND project_id = $2
             FOR UPDATE",
            &[&MACHINE, &PROJECT],
        )
        .await?;
        let first = runtime.start(FIRST, start_request(Some(PLAN_PATH), false));
        let second = runtime.start(FIRST, start_request(Some(PLAN_PATH), false));
        let (first, second) = if concurrent {
            let mut parent_client = controls.get().await?;
            let parent_lock = parent_client.transaction().await?;
            parent_lock
                .query_one(
                    "SELECT id FROM tasks WHERE id = $1 FOR NO KEY UPDATE",
                    &[&ROOT],
                )
                .await?;
            let parent_pid: i32 = parent_lock
                .query_one("SELECT pg_backend_pid()", &[])
                .await?
                .get(0);
            let mut starts = std::pin::pin!(async { tokio::try_join!(first, second) });
            let both_waiting = async {
                let observer = controls.get().await?;
                loop {
                    let row = observer
                        .query_one(
                            "WITH RECURSIVE blocked(pid) AS (
                                 SELECT $2::int
                                 UNION
                                 SELECT a.pid FROM pg_stat_activity a JOIN blocked b
                                   ON b.pid = ANY(pg_blocking_pids(a.pid))
                                 WHERE a.datname = current_database() AND a.application_name = $1
                             )
                             SELECT count(*) FROM blocked WHERE pid <> $2",
                            &[&"gobby-gdaemon-expansion-cleanup-test", &parent_pid],
                        )
                        .await?;
                    if row.get::<_, i64>(0) == 2 {
                        break;
                    }
                }
                Ok::<_, anyhow::Error>(())
            };
            tokio::select! {
                ended = &mut starts => panic!(
                    "concurrent starts ended before the parent lock was released: {:?}",
                    ended.map(|(first, second)| (first.id, second.id)),
                ),
                waiting = timeout(Duration::from_secs(2), both_waiting) => {
                    waiting.context("both starts reached the locked parent")??;
                }
            }
            parent_lock.rollback().await?;
            starts
                .await
                .expect("both callers get the same live expansion")
        } else {
            (
                first.await.expect("the first caller starts an expansion"),
                second
                    .await
                    .expect("the second caller reuses the live expansion"),
            )
        };
        assert_eq!(first.id, second.id);
        assert_eq!(
            lock.query("SELECT id FROM expansion_runs", &[])
                .await?
                .len(),
            1
        );
        lock.rollback().await?;
        let result = waiter
            .wait(first.id, Some(Duration::from_secs(10)), &reads)
            .await
            .expect("the reused run must settle");
        assert_eq!(result["status"], "compiled");
        timeout(Duration::from_secs(2), wake.0.notified()).await?;
        Ok::<_, anyhow::Error>(first.id)
    })?;
    assert_eq!(notice_count(&fixture, id), 1);
    Ok(fixture
        .query("SELECT run_id FROM expansion_worker_entries", &[])
        .len())
}

#[test]
fn repeated_start_reuses_the_live_expansion() -> Result<()> {
    assert_eq!(observed_workers_for_duplicate_starts(false)?, 1);
    Ok(())
}

#[test]
fn concurrent_starts_reuse_the_same_live_expansion() -> Result<()> {
    assert_eq!(observed_workers_for_duplicate_starts(true)?, 1);
    Ok(())
}

#[test]
fn reused_run_settling_before_subscription_commit_is_visible_to_the_caller() -> Result<()> {
    let fixture = fixture();
    let id = run(&fixture, "running", 0, false);
    fixture.sql(
        "CREATE FUNCTION pause_expansion_subscription() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           PERFORM pg_advisory_xact_lock(72817);
           RETURN NEW;
         END $$;
         CREATE TRIGGER pause_expansion_subscription BEFORE INSERT ON completion_subscribers
         FOR EACH ROW EXECUTE FUNCTION pause_expansion_subscription();",
    );
    let pool = pool(&fixture);
    let (runtime, _) = runtime(&pool, &Arc::new(CompletionWaiter::default()));
    let controls = control_pool(&fixture)?;
    fixture.run(async {
        let mut client = controls.get().await?;
        let gate = client.transaction().await?;
        gate.query_one("SELECT pg_advisory_xact_lock(72817)", &[])
            .await?;
        let mut start = std::pin::pin!(runtime.start(SECOND, start_request(None, false)));
        let subscription_blocked = async {
            let observer = controls.get().await?;
            loop {
                let locks = observer
                    .query(
                        "SELECT 1 FROM pg_locks WHERE locktype = 'advisory' AND objid = 72817
                         AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
                         AND NOT granted",
                        &[],
                    )
                    .await?;
                if !locks.is_empty() {
                    break;
                }
            }
            Ok::<_, anyhow::Error>(())
        };
        tokio::select! {
            result = &mut start => panic!(
                "reused start returned before subscribing: {:?}",
                result.as_ref().map(|run| (run.id, run.status)),
            ),
            ready = timeout(Duration::from_secs(2), subscription_blocked) => {
                ready.context("start reached its subscription write")??;
            }
        }
        assert_eq!(
            runtime.cancel(id).await?.status,
            ExpansionStatus::Cancelled
        );
        gate.rollback().await?;

        let reused = start.await.expect("reused start commits its subscription");

        assert_eq!(reused.id, id);
        assert_eq!(reused.status, ExpansionStatus::Cancelled);
        Ok::<_, anyhow::Error>(())
    })?;
    assert_eq!(notices_for(&fixture, SECOND, id), 0);
    assert!(
        fixture
            .query(
                "SELECT 1 FROM completion_subscribers WHERE completion_id = $1 AND session_id = $2",
                &[&id, &SECOND],
            )
            .is_empty()
    );
    Ok(())
}
