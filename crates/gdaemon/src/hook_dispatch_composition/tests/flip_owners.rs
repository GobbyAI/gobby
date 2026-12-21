//! The dormant owners the flip composes: one receipt preparer, fenced startup-mark writes and
//! the SessionStart transcript recheck ahead of the reconcile body.

use anyhow::{Context, Result};
use gobby_agents::activation::ActivationError;
use gobby_core::{domain_error::DomainError, write_fence::WriteFence};
use gobby_ingress::sessions::startup_deferral::StartupMarkWriter;
use serde_json::Value;

use super::{
    recorded_receipt::{
        before_tool, insert_recorded_rule, native_receipt_lifecycle, recorded_staged_case,
    },
    *,
};
use crate::{
    front_door::hook_runtime::policy::SessionActivation,
    hook_activation_reconcile::{
        AgentRunLookup, AgentRunRecovery, DefaultAgentActivation, SessionStartActivation,
        TerminalPickup, TerminalPickupBackfill, VerifiedSessionStart,
    },
    hook_preparation::SessionStartTranscriptActivation,
    hook_startup_registration::HookStartupRegistration,
};

const FLIP_DELIVERY_ID: &str = "flip-owner-receipt";
const OTHER_PROJECT: Uuid = Uuid::from_u128(211);
const MATCHED: Uuid = Uuid::from_u128(212);
const OTHER_MACHINE_ROW: Uuid = Uuid::from_u128(213);
const OTHER_PROJECT_ROW: Uuid = Uuid::from_u128(214);
const TERMINAL_SEAT: Uuid = Uuid::from_u128(215);
const SEAT_THREAD: &str = "flip-owner-seat";
const FRESH_THREAD: &str = "flip-owner-fresh";
const DEPLOYMENT: &str = "flip-owner-deployment";

fn fixture_pool(database: &RunDatabase, application_name: &str) -> Result<Pool> {
    Ok(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: application_name.into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?)
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

/// A reconcile deadline these rows never reach.
fn ample() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

async fn deliver_staged(
    composition: &HookDispatchComposition<'_>,
    manager: &mut HookManager,
    case: &Value,
    receipt_delivery_id: Option<&str>,
) -> Result<Result<HookResponse, DispatchError>> {
    let mut delivery = before_tool(LOCAL_SESSION);
    delivery.data = serde_json::from_value(case["event"]["data"].clone())?;
    Ok(composition
        .dispatch(
            manager,
            AdmittedDelivery {
                event: &mut delivery,
                receipt_delivery_id,
                scope: EpochScope::Local,
                caller: Some(HookCallerScope::Project {
                    caller_project: PROJECT,
                    admitted_project: Some(PROJECT),
                }),
                received_at: OffsetDateTime::UNIX_EPOCH,
                deadline: Instant::now() + Duration::from_secs(5),
                admission: &mut Release,
            },
        )
        .await)
}

async fn receipt_rows(pool: &Pool) -> Result<Vec<(Uuid, String, String)>> {
    Ok(pool
        .get()
        .await?
        .query(
            "SELECT receipt_id, original_envelope_id, state FROM hook_receipt_effects
             WHERE session_id = $1 ORDER BY created_at",
            &[&LOCAL_SESSION],
        )
        .await?
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect())
}

#[test]
fn receipt_manager_prepares_one_receipt_per_delivery() -> Result<()> {
    let case = recorded_staged_case()?;
    let mut definition = case["rules"][0].clone();
    let name = definition
        .as_object_mut()
        .and_then(|rule| rule.remove("name"))
        .context("recorded staged rule name")?;
    let name = name.as_str().context("recorded staged rule name string")?;
    let database = database()?;
    runtime()?.block_on(async {
        let pool = Arc::new(fixture_pool(&database, "gobby-gdaemon-flip-receipt-test")?);
        seed(&pool).await?;
        insert_recorded_rule(&pool, name, &definition).await?;
        let driver = NativeRuleDriver::new(
            HubRuleSource::new(Arc::clone(&pool)),
            OwnedHubDriverStore::new(Arc::clone(&pool), HUB),
            hook_definition_reads(Arc::clone(&pool)),
            native_receipt_lifecycle(),
        );
        let fixture = Fixture::default();
        let status: StatusSink = Arc::new(|_| {});
        let rows = HookRows::new(&pool, &status, None, HUB);
        let coordinator = SessionCoordinator::default();
        let (_worker_tx, worker_rx) = tokio::sync::watch::channel(None);
        let worker = WorkerOps::new(worker_rx);
        let composition = HookDispatchComposition {
            mcp_registry: None,
            pool: &pool,
            rows: &rows,
            coordinator: &coordinator,
            hub_machine: HUB,
            project: PassProject::Project(PROJECT),
            worker: &worker,
            remaining_preparation: &fixture,
            receipt_inbox: None,
            terminal: &fixture,
            refs: None,
            project_reads: &fixture,
            health: &fixture,
            transcript: &UnboundCompactionReader,
            deferred: &UnboundDeferredMaterialization,
            handlers: &fixture,
            rules: &driver,
            observers: &fixture,
            webhooks: &fixture,
        };
        let mut manager = HookDispatchComposition::receipt_manager(Arc::clone(&pool));

        // A delivery the hook client cannot acknowledge prepares no receipt.
        let unreceipted = deliver_staged(&composition, &mut manager, &case, None).await?;
        assert_eq!(
            receipt_rows(&pool).await?,
            Vec::new(),
            "no delivery id, no receipt: {unreceipted:?}"
        );

        let response =
            deliver_staged(&composition, &mut manager, &case, Some(FLIP_DELIVERY_ID)).await?;
        let prepared = receipt_rows(&pool).await?;
        assert_eq!(
            prepared.len(),
            1,
            "one receipt for the delivery: {response:?}"
        );
        let (receipt_id, envelope, state) = &prepared[0];
        assert_eq!(envelope, FLIP_DELIVERY_ID);
        assert_eq!(state, "prepared");
        let response = response.expect("the receipted delivery is answered");
        assert_eq!(
            response.metadata["_gobby_delivery_receipt"]["receipt_id"],
            json!(receipt_id.to_string()),
            "the response carries the manager's only receipt"
        );
        Ok(())
    })
}

async fn seed_terminal_seat(pool: &Pool) -> Result<()> {
    let client = pool.get().await?;
    client
        .execute(
            "INSERT INTO sessions
                (id, external_id, machine_id, source, project_id, status, session_type)
             VALUES ($1, $2, $3, 'codex', $4, 'active', 'terminal')",
            &[&TERMINAL_SEAT, &SEAT_THREAD, &HUB, &PROJECT],
        )
        .await?;
    client
        .execute(
            "INSERT INTO session_startup_marks (machine_id, source, external_id)
             VALUES ($1, 'codex', $2)",
            &[&HUB.to_string(), &SEAT_THREAD],
        )
        .await?;
    drop(client);
    seed_deployment(pool).await
}

/// The deployment row the write fence's prelude checks for an armed fixture pool.
async fn seed_deployment(pool: &Pool) -> Result<()> {
    pool.get()
        .await?
        .execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ($1, 1, 'synthetic')",
            &[&DEPLOYMENT],
        )
        .await?;
    Ok(())
}

fn armed_pool(database: &RunDatabase, application_name: &str) -> Result<Pool> {
    Ok(fixture_pool(database, application_name)?.with_fence(WriteFence::new(DEPLOYMENT, 1)))
}

async fn marks(pool: &Pool, thread: &str) -> Result<i64> {
    Ok(pool
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM session_startup_marks
             WHERE machine_id = $1 AND source = 'codex' AND external_id = $2",
            &[&HUB.to_string(), &thread],
        )
        .await?
        .get(0))
}

#[test]
fn startup_mark_writes_refuse_an_unarmed_pool() -> Result<()> {
    let database = database()?;
    runtime()?.block_on(async {
        let unarmed = fixture_pool(&database, "gobby-gdaemon-flip-unarmed-test")?;
        seed(&unarmed).await?;
        seed_terminal_seat(&unarmed).await?;
        let status: StatusSink = Arc::new(|_| {});
        let hub = HUB.to_string();
        let key = |external_id| StartupKey {
            machine_id: &hub,
            source: SessionSource::Codex,
            external_id,
        };

        let rows = HookRows::new(&unarmed, &status, None, HUB);
        let owner = HookStartupRegistration::new(&unarmed, &rows);
        let deleted = owner.delete_mark(key(SEAT_THREAD)).await;
        assert_eq!(
            marks(&unarmed, SEAT_THREAD).await?,
            1,
            "an unarmed pool keeps the mark: {deleted:?}"
        );
        assert_eq!(deleted, Err(DispatchError::SeamUnavailable));
        let recorded = owner.record_mark(key(FRESH_THREAD)).await;
        assert_eq!(
            marks(&unarmed, FRESH_THREAD).await?,
            0,
            "an unarmed pool writes no mark: {recorded:?}"
        );
        assert_eq!(recorded, Err(DispatchError::SeamUnavailable));

        let armed = armed_pool(&database, "gobby-gdaemon-flip-armed-test")?;
        let rows = HookRows::new(&armed, &status, None, HUB);
        let owner = HookStartupRegistration::new(&armed, &rows);
        owner.delete_mark(key(SEAT_THREAD)).await?;
        assert_eq!(
            marks(&armed, SEAT_THREAD).await?,
            0,
            "an armed pool deletes"
        );
        owner.record_mark(key(FRESH_THREAD)).await?;
        assert_eq!(
            marks(&armed, FRESH_THREAD).await?,
            1,
            "an armed pool records"
        );
        Ok(())
    })
}

/// Reconcile-body seams that confirm no run and change no column. Each activation records the
/// session and the transcript path stored when the body reached it.
struct BodySeams {
    pool: Arc<Pool>,
    activated: Mutex<Vec<(Uuid, Option<String>)>>,
}

impl AgentRunRecovery for BodySeams {
    fn lookup(&self, _: Uuid, _: Uuid, _: Option<Uuid>) -> BoxFut<'_, AgentRunLookup> {
        Box::pin(async { AgentRunLookup::ConfirmedAbsent })
    }
}

impl TerminalPickupBackfill for BodySeams {
    fn backfill(
        &self,
        _: Uuid,
        _: Uuid,
        _: Uuid,
        _: TerminalPickup,
    ) -> BoxFut<'_, Result<bool, DomainError>> {
        Box::pin(async { Ok(false) })
    }
}

impl DefaultAgentActivation for BodySeams {
    fn activate(
        &self,
        start: VerifiedSessionStart,
        _deadline: tokio::time::Instant,
    ) -> BoxFut<'_, Result<SessionStartActivation, ActivationError>> {
        Box::pin(async move {
            let stored = stored_transcript(&self.pool, start.session_id)
                .await
                .expect("the transcript path at activation");
            self.activated
                .lock()
                .unwrap()
                .push((start.session_id, stored));
            Ok(SessionStartActivation::Unbound)
        })
    }
}

async fn seed_codex_rows(pool: &Pool) -> Result<()> {
    let client = pool.get().await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'flip-other-project')",
            &[&OTHER_PROJECT],
        )
        .await?;
    for (id, machine, project) in [
        (MATCHED, HUB, PROJECT),
        (OTHER_MACHINE_ROW, FOREIGN, PROJECT),
        (OTHER_PROJECT_ROW, HUB, OTHER_PROJECT),
    ] {
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
                 VALUES ($1, $2, $3, 'codex', $4, 'active')",
                &[&id, &id.to_string(), &machine, &project],
            )
            .await?;
    }
    Ok(())
}

async fn stored_transcript(pool: &Pool, session: Uuid) -> Result<Option<String>> {
    Ok(pool
        .get()
        .await?
        .query_one(
            "SELECT transcript_path FROM sessions WHERE id = $1",
            &[&session],
        )
        .await?
        .get(0))
}

fn session_start(session: Uuid, transcript: &Path) -> HookEvent {
    let mut event = event(session);
    event.event_type = HookEventType::SessionStart;
    event.source = SessionSource::Codex;
    event
        .data
        .insert("transcript_path".into(), json!(transcript));
    event
}

/// A Codex home whose reported transcripts sit under the configured Codex root, the only
/// root the SessionStart recheck accepts.
struct CodexHome {
    home: tempfile::TempDir,
}

impl CodexHome {
    fn new() -> Result<Self> {
        let home = tempfile::tempdir()?;
        std::fs::create_dir_all(home.path().join(".codex/sessions"))?;
        Ok(Self { home })
    }

    fn folders(&self) -> gobby_sessions::transcripts::paths::TranscriptFolders {
        gobby_sessions::transcripts::paths::TranscriptFolders::new(self.home.path(), None)
    }

    fn transcript(&self, session: Uuid) -> Result<std::path::PathBuf> {
        let path = self
            .home
            .path()
            .join(".codex/sessions")
            .join(format!("rollout-{session}.jsonl"));
        std::fs::write(
            &path,
            json!({"type": "session_meta", "payload": {"id": session, "originator": "codex-tui"}})
                .to_string(),
        )?;
        Ok(path)
    }
}

/// The production activation built through the composition, with recording body seams.
fn codex_activation(
    pool: &Arc<Pool>,
    codex: &CodexHome,
) -> (
    crate::hook_activation_reconcile::ActivationReconcile,
    Arc<BodySeams>,
) {
    let seams = Arc::new(BodySeams {
        pool: Arc::clone(pool),
        activated: Mutex::default(),
    });
    let transcript_activation = SessionStartTranscriptActivation::new(
        Arc::clone(pool),
        Arc::new(|_| {}),
        Arc::new(SessionCoordinator::default()),
        HUB,
        Some(codex.folders()),
    );
    let activation = HookDispatchComposition::session_activation(
        Arc::clone(pool),
        HUB,
        transcript_activation,
        seams.clone(),
        seams.clone(),
        seams.clone(),
    );
    (activation, seams)
}

async fn variable_rows(pool: &Pool, session: Uuid) -> Result<i64> {
    Ok(pool
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM session_variables WHERE session_id = $1",
            &[&session],
        )
        .await?
        .get(0))
}

/// Pin 9774(e), the activation half: session activation built from a pool that was never
/// armed refuses before any of its steps writes, so the transcript recheck, the reconcile
/// body's agent activation and its variable markers all leave the session untouched. The same
/// build from an armed pool activates.
#[test]
fn session_activation_refuses_an_unarmed_pool() -> Result<()> {
    let database = database()?;
    let codex = CodexHome::new()?;
    runtime()?.block_on(async {
        let unarmed = Arc::new(fixture_pool(
            &database,
            "gobby-gdaemon-flip-activation-unarmed-test",
        )?);
        seed(&unarmed).await?;
        seed_codex_rows(&unarmed).await?;
        seed_deployment(&unarmed).await?;
        let path = codex.transcript(MATCHED)?;
        let event = session_start(MATCHED, &path);

        let (activation, seams) = codex_activation(&unarmed, &codex);
        let outcome = activation
            .reconcile(
                &event,
                MATCHED,
                Some(PROJECT),
                Some(EpochScope::Local),
                ample(),
            )
            .await;
        assert!(
            matches!(outcome, Err(DriverError::SeamUnavailable)),
            "an unarmed pool refuses session activation: {outcome:?}"
        );
        assert_eq!(
            stored_transcript(&unarmed, MATCHED).await?,
            None,
            "an unarmed pool records no transcript path"
        );
        assert!(
            seams.activated.lock().unwrap().is_empty(),
            "an unarmed pool reaches no agent activation"
        );
        assert_eq!(
            variable_rows(&unarmed, MATCHED).await?,
            0,
            "an unarmed pool writes no reconcile variables"
        );

        let armed = Arc::new(armed_pool(
            &database,
            "gobby-gdaemon-flip-activation-armed-test",
        )?);
        let (activation, seams) = codex_activation(&armed, &codex);
        let outcome = activation
            .reconcile(
                &event,
                MATCHED,
                Some(PROJECT),
                Some(EpochScope::Local),
                ample(),
            )
            .await;
        assert!(outcome.is_ok(), "an armed pool activates: {outcome:?}");
        assert_eq!(
            stored_transcript(&armed, MATCHED).await?,
            Some(path.to_string_lossy().into_owned()),
            "an armed pool records the reported transcript"
        );
        assert_eq!(
            seams.activated.lock().unwrap().len(),
            1,
            "an armed pool reaches the agent activation once"
        );
        Ok(())
    })
}

#[test]
fn session_activation_rechecks_the_matched_transcript_once() -> Result<()> {
    let database = database()?;
    let codex = CodexHome::new()?;
    let transcript = |session: Uuid| codex.transcript(session);
    runtime()?.block_on(async {
        let pool = Arc::new(armed_pool(&database, "gobby-gdaemon-flip-activation-test")?);
        seed(&pool).await?;
        seed_codex_rows(&pool).await?;
        seed_deployment(&pool).await?;
        let (activation, seams) = codex_activation(&pool, &codex);

        // A row on another machine or in another project is outside the admitted scope. The
        // recheck refuses it, so either step may answer with an error; only the row matters.
        for session in [OTHER_MACHINE_ROW, OTHER_PROJECT_ROW] {
            let event = session_start(session, &transcript(session)?);
            let outcome = activation
                .reconcile(
                    &event,
                    session,
                    Some(PROJECT),
                    Some(EpochScope::Local),
                    ample(),
                )
                .await;
            assert_eq!(
                stored_transcript(&pool, session).await?,
                None,
                "out-of-scope row keeps its transcript path: {outcome:?}"
            );
        }

        let path = transcript(MATCHED)?;
        let outcome = activation
            .reconcile(
                &session_start(MATCHED, &path),
                MATCHED,
                Some(PROJECT),
                Some(EpochScope::Local),
                ample(),
            )
            .await;
        assert_eq!(
            stored_transcript(&pool, MATCHED).await?,
            Some(path.to_string_lossy().into_owned()),
            "the matched row records the reported transcript: {outcome:?}"
        );
        assert!(
            outcome.is_ok(),
            "the matched activation succeeds: {outcome:?}"
        );
        assert_eq!(
            *seams.activated.lock().unwrap(),
            vec![(MATCHED, Some(path.to_string_lossy().into_owned()))],
            "the reconcile body runs once, for the matched row only, after the recheck recorded it"
        );
        Ok(())
    })
}
