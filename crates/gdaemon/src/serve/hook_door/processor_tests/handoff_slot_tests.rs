//! #27667: the composed native processor fills the dead handoff slot of the recovery order.
//! It resumes staged compact handoffs there, and nowhere else.

use std::sync::atomic::AtomicBool;

use gobby_core::family::lifecycle::{HookError, SpawnKind};
use gobby_core::recovery_step::{
    NativeRecoveryStep, RecoveryRegistry, Registration, StepInput, StepOutput, StepTiming,
};
use gobby_sessions::handoff_dispatch::{
    ClaimSite, CompactRecovery, claim_staged_compact, compact_recovery_candidates,
    prepare_compact_continuation,
};
use gobby_terminals::family::{RouteLatch, WsRoutes};

use super::*;
use crate::hook_handoff_delivery::{Owner as HandoffOwner, ProductionHandoff};
use crate::state::TerminalRouteSlot;
use crate::wake_host::{NativeAttentionHost, NativeComposerLedger};

const SLOT: RecoverySlot = RecoverySlot::DeadHandoffResume;
const USER: Uuid = Uuid::from_u128(20);
const PROJECT: Uuid = Uuid::from_u128(21);
/// The child session of a run that the barrier left queued.
const QUEUED: Uuid = Uuid::from_u128(22);
/// The daemon that dispatched the attempt and died.
const DEAD_OWNER: Uuid = Uuid::from_u128(23);
const DEADLINE: Duration = Duration::from_secs(10);

/// The barrier, the handoff slot and one slot after it.
static SLOTS: LazyLock<Vec<SlotSpec>> = LazyLock::new(|| {
    RECOVERY_ORDER
        .iter()
        .copied()
        .filter(|spec| {
            matches!(
                spec.slot,
                RecoverySlot::HookInboxDrain
                    | RecoverySlot::HookBarrierClassification
                    | SLOT
                    | RecoverySlot::WakeReplayOpen
            )
        })
        .collect()
});

struct Composed {
    _home: tempfile::TempDir,
    ctx: FamilyContext,
    pool: Arc<Pool>,
    registry: RecoveryRegistry,
}

impl Composed {
    /// Publishes a door whose native processor owns this machine's handoffs.
    async fn new(database: &RunDatabase, registry: RecoveryRegistry) -> Result<Self> {
        let Fixture {
            home,
            mut parts,
            served,
            ..
        } = Fixture::with_processor_override(RouteBackend::Native, false, Some(database)).await?;
        let pool = parts.serve_pool.clone().context("fixture pool")?;
        let extensions = &mut parts.extensions;
        extensions.insert(RouteLatch::new(RouteBackend::Native, WsRoutes::Registered)?);
        // No terminal route: an attempt that this daemon may type settles as failed at once.
        extensions.insert_shared(TerminalRouteSlot::default());
        extensions.insert(NativeComposerLedger::default());
        extensions.insert(NativeAttentionHost::new(
            Arc::clone(&pool),
            MACHINE,
            None,
            Arc::new(|_| {}),
        ));
        extensions.insert(registry.clone());
        publish_door(served, &mut parts, true).await;
        Ok(Self {
            _home: home,
            ctx: FamilyContext::new(parts),
            pool,
            registry,
        })
    }

    /// What the production composition registered for the slot.
    fn registration(&self) -> Result<Registration> {
        self.registry
            .freeze()
            .into_iter()
            .find(|entry| entry.slot == SLOT)
            .context("the native processor registers the dead handoff slot")
    }

    /// Waits for every delivery this daemon admitted.
    async fn finish(&self) -> Result<()> {
        let owner = self
            .ctx
            .extension::<HandoffOwner>()
            .context("native handoff owner")?;
        tokio::time::timeout(DEADLINE, owner.stop()).await?;
        shutdown(bind(&self.ctx)).await;
        Ok(())
    }

    async fn variables(&self) -> Result<Value> {
        Ok(self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT variables FROM session_variables WHERE session_id = $1",
                &[&SESSION],
            )
            .await?
            .get(0))
    }

    async fn wait_until(&self, reached: impl Fn(&Value) -> bool) -> Result<Value> {
        tokio::time::timeout(DEADLINE, async {
            loop {
                let variables = self.variables().await?;
                if reached(&variables) {
                    return Ok(variables);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .context("the handoff did not reach the expected state")?
    }
}

fn settled(variables: &Value) -> bool {
    variables.get("set_handoff_pending").is_none()
}

/// Stages one compact handoff of a local terminal session. Recovery's own reader checks it.
async fn stage(pool: &Pool) -> Result<String> {
    let handoff = Uuid::new_v4();
    let attempt = handoff.simple().to_string();
    let client = pool.get().await?;
    client
        .execute(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1, 'handoff-slot@example.invalid', 'Fixture', 'unused')
             ON CONFLICT DO NOTHING",
            &[&USER],
        )
        .await?;
    client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
            &[&MACHINE, &USER],
        )
        .await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'handoff-slot') ON CONFLICT DO NOTHING",
            &[&PROJECT],
        )
        .await?;
    client
        .execute(
            "INSERT INTO sessions
                (id, external_id, machine_id, project_id, source, session_type, status)
             VALUES ($1, $2, $3, $4, 'claude', 'terminal', 'idle')
             ON CONFLICT DO NOTHING",
            &[&SESSION, &SESSION.to_string(), &MACHINE, &PROJECT],
        )
        .await?;
    client
        .execute(
            "INSERT INTO session_handoffs (id, session_id, payload_version, current_state,
                next_steps_json, what_was_accomplished_json, key_decisions_json,
                problems_encountered_json, what_didnt_work_json, blockers_json, notes_json,
                references_json, rendered_markdown, content_sha256, authored_at)
             VALUES ($1, $2, 1, 'fixture', $3, '[]', '[]', '[]', '[]', '[]', '[]', '[]',
                'fixture', repeat('0', 64), $4)",
            &[
                &handoff,
                &SESSION,
                &json!(["Continue fixture"]),
                &Utc::now(),
            ],
        )
        .await?;
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables, updated_at)
             VALUES ($1, $2, $3)
             ON CONFLICT (session_id) DO UPDATE SET variables = EXCLUDED.variables",
            &[
                &SESSION,
                &json!({"set_handoff_pending": {
                    "attempt_id": attempt, "clear_session": false, "handoff_record_id": handoff,
                }, "_handoff_turn_end_pending": true}),
                &Utc::now(),
            ],
        )
        .await?;
    drop(client);
    let candidates = compact_recovery_candidates(pool, MACHINE, Uuid::nil()).await?;
    assert!(
        matches!(
            candidates.as_slice(),
            [CompactRecovery::Dispatch { session_id, attempt_id }]
                if *session_id == SESSION && *attempt_id == attempt
        ),
        "recovery must see the staged handoff"
    );
    Ok(attempt)
}

/// The step the composition registered, watched for the hold it finds when it starts.
struct Watched {
    step: Arc<dyn NativeRecoveryStep>,
    held_before: AtomicBool,
}

impl NativeRecoveryStep for Watched {
    fn run<'a>(
        &'a self,
        ctx: &'a FamilyContext,
        input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        let held = ctx
            .extension::<NativeAttentionHost>()
            .is_some_and(|host| host.turn_end_idle_held(QUEUED));
        self.held_before.store(held, Ordering::SeqCst);
        self.step.run(ctx, input)
    }
}

fn driver(ctx: &FamilyContext, registration: Registration) -> RecoveryDriver {
    RecoveryDriver::new(
        &SLOTS,
        vec![registration],
        Vec::new(),
        ctx.clone(),
        RecoveryProgress::new(),
        RunMode::Standalone,
        0,
    )
}

/// Runs one recovery round with a complete barrier that leaves `QUEUED` queued. The worker
/// answers only the slots it owns. Returns the failed slots.
async fn round(driver: &RecoveryDriver, generation: u64) -> Result<Vec<RecoverySlot>> {
    let results = [
        json!({
            "_type": "HookInboxBarrierResult",
            "replayed": 0,
            "timed_out": false,
            "unresolved_run_ids": [],
            "unresolved_session_ids": [],
            "residue_hook_count": 0,
            "live_hook_count": 0,
            "receipt_count": 0,
        }),
        json!({
            "settled": true,
            "session_recovery_safe": true,
            "excluded_session_ids": [],
            "queued_run_ids": ["queued-run"],
            "queued_session_ids": [QUEUED.to_string()],
        }),
        Value::Null,
    ];
    let replies = results.into_iter().enumerate().map(|(index, result)| {
        Ok(json!({
            "protocol_version": 1,
            "generation": generation,
            "operation_id": format!("{generation}:{}", index + 1),
            "result": result,
        })
        .to_string()
        .into_bytes())
    });
    let mut channel = ScriptedChannel::replying(replies);
    let mut session = WorkerSession::new(generation).expect("nonzero worker generation");
    let progress = StartupProgress::new();
    let round = driver.begin_round(&progress);
    driver.note_spawned();
    let report = driver
        .run_order(&mut channel, &mut session, round, 0, &progress)
        .await
        .map_err(|error| anyhow::anyhow!("recovery round: {error:?}"))?;
    assert_eq!(channel.requests.len(), 3, "the worker runs no handoff op");
    assert!(
        driver.succeeded().contains(&RecoverySlot::WakeReplayOpen),
        "the slot after the handoffs still runs"
    );
    driver.note_child_exited(&progress);
    driver.note_worker_reaped();
    Ok(report.failed)
}

#[test]
fn a_complete_barrier_resumes_a_staged_handoff_once_after_the_queued_hold() -> Result<()> {
    with_registration_database(async |database| {
        let composed = Composed::new(database, RecoveryRegistry::default()).await?;
        let attempt = stage(&composed.pool).await?;
        let registration = composed.registration()?;
        assert_eq!(registration.family, "hooks");
        assert_eq!(registration.timing, StepTiming::EveryStart);
        let watched = Arc::new(Watched {
            step: Arc::clone(&registration.step),
            held_before: AtomicBool::new(false),
        });
        let driver = driver(
            &composed.ctx,
            Registration {
                step: watched.clone(),
                ..registration
            },
        );

        assert_eq!(round(&driver, 1).await?, []);
        assert!(
            watched.held_before.load(Ordering::SeqCst),
            "the queued session is held before any handoff is delivered"
        );
        let delivered = composed.wait_until(settled).await?;
        assert_eq!(delivered["failed_handoff_attempt"]["attempt_id"], attempt);

        assert_eq!(round(&driver, 2).await?, []);
        composed.finish().await?;
        assert_eq!(
            composed.variables().await?,
            delivered,
            "a worker respawn delivers nothing twice"
        );
        Ok(())
    })
}

#[test]
fn a_respawn_keeps_the_owner_of_an_attempt_that_may_have_been_submitted() -> Result<()> {
    with_registration_database(async |database| {
        let composed = Composed::new(database, RecoveryRegistry::default()).await?;
        let attempt = stage(&composed.pool).await?;
        let dead = claim_staged_compact(
            &composed.pool,
            SESSION,
            &attempt,
            DEAD_OWNER,
            ClaimSite::Stop,
        )
        .await?
        .context("the dead owner claimed the attempt")?;
        assert!(prepare_compact_continuation(&composed.pool, &dead).await?);
        let owner_of = |variables: &Value| {
            variables["set_handoff_pending"]["dispatch_owner"]
                .as_str()
                .map(str::to_owned)
        };
        assert_eq!(
            owner_of(&composed.variables().await?),
            Some(DEAD_OWNER.to_string())
        );
        let driver = driver(&composed.ctx, composed.registration()?);

        assert_eq!(round(&driver, 1).await?, []);
        let reclaimed = composed
            .wait_until(|variables| {
                owner_of(variables).is_some_and(|owner| owner != DEAD_OWNER.to_string())
            })
            .await?;
        assert_eq!(round(&driver, 2).await?, []);
        assert_eq!(
            composed.variables().await?["set_handoff_pending"],
            reclaimed["set_handoff_pending"],
            "the respawned worker's round finds its own live attempt"
        );

        composed.finish().await?;
        let settled = composed.variables().await?;
        assert_eq!(
            settled["context_compact_handoff_result"]["error_code"], "compact_unconfirmed",
            "a possible submission is confirmed, never typed again"
        );
        Ok(())
    })
}

#[test]
fn an_incomplete_or_missing_barrier_resumes_nothing() -> Result<()> {
    with_registration_database(async |database| {
        let composed = Composed::new(database, RecoveryRegistry::default()).await?;
        stage(&composed.pool).await?;
        let staged = composed.variables().await?;
        let step = composed.registration()?.step;
        for barrier_complete in [Some(false), None] {
            let output = step
                .run(
                    &composed.ctx,
                    StepInput {
                        spawn: SpawnKind::FirstStart,
                        restart_horizon_ms: 0,
                        drain: None,
                        outcome: None,
                        barrier: None,
                        barrier_complete,
                    },
                )
                .await
                .map_err(|error| anyhow::anyhow!("{barrier_complete:?}: {error:?}"))?;
            assert_eq!(output, StepOutput::Done, "{barrier_complete:?}");
        }
        composed.finish().await?;
        assert_eq!(composed.variables().await?, staged);
        Ok(())
    })
}

#[test]
fn a_failed_resume_fails_only_its_slot() -> Result<()> {
    with_registration_database(async |database| {
        let composed = Composed::new(database, RecoveryRegistry::default()).await?;
        let driver = driver(&composed.ctx, composed.registration()?);
        composed
            .pool
            .get()
            .await?
            .batch_execute(
                "RESET ROLE; ALTER TABLE session_variables RENAME TO unreadable_variables;
                 SET ROLE gobby_daemon_runtime",
            )
            .await?;
        assert_eq!(round(&driver, 1).await?, [SLOT]);
        composed.finish().await
    })
}

#[test]
fn installing_the_processor_resumes_nothing_by_itself() -> Result<()> {
    with_registration_database(async |database| {
        // The staged handoff exists before the daemon that installs the processor starts.
        let earlier =
            Fixture::with_processor_override(RouteBackend::Native, true, Some(database)).await?;
        let pool = earlier.parts.serve_pool.clone().context("fixture pool")?;
        stage(&pool).await?;
        shutdown(Some(earlier.served)).await;

        let composed = Composed::new(database, RecoveryRegistry::default()).await?;
        composed.finish().await?;
        let candidates = compact_recovery_candidates(&pool, MACHINE, Uuid::nil()).await?;
        assert_eq!(candidates.len(), 1);
        assert_eq!(
            composed.variables().await?["set_handoff_pending"].get("dispatch_owner"),
            None,
            "only the recovery slot may claim a staged handoff"
        );
        Ok(())
    })
}

#[test]
fn the_owner_row_follows_the_composed_native_recovery() -> Result<()> {
    with_registration_database(async |database| {
        let row = OWNER_TABLE
            .iter()
            .find(|row| row.keys.contains(&OwnerKey::Recovery(SLOT)))
            .context("the dead handoff slot has an owner row")?;
        assert_eq!(row.family, "hooks");

        // A native processor without the native terminal owner leaves the slot to Python.
        let Fixture {
            home: _home,
            mut parts,
            served,
            ..
        } = Fixture::with_processor_override(RouteBackend::Native, false, Some(database)).await?;
        publish_door(served, &mut parts, true).await;
        let plain = FamilyContext::new(parts);
        assert!(matches!(
            plain.extension::<ProcessorOwner>().as_deref(),
            Some(ProcessorOwner::Native(_))
        ));
        assert!(plain.extension::<ProductionHandoff>().is_none());
        assert!(!(row.cut)(&plain));
        shutdown(bind(&plain)).await;

        let composed = Composed::new(database, RecoveryRegistry::default()).await?;
        assert!((row.cut)(&composed.ctx));
        composed.finish().await
    })
}

#[test]
fn a_refused_registration_leaves_no_native_processor() -> Result<()> {
    with_registration_database(async |database| {
        let registry = RecoveryRegistry::default();
        registry.freeze();
        let composed = Composed::new(database, registry).await?;
        assert!(matches!(
            composed.ctx.extension::<ProcessorOwner>().as_deref(),
            Some(ProcessorOwner::Unavailable(_))
        ));
        assert!(
            bind(&composed.ctx).is_none(),
            "the refused door is not served"
        );
        let lanes = composed.ctx.extension::<Lanes>().context("hook lanes")?;
        assert!(!lanes.processor().context("lane processor")?.is_running());
        Ok(())
    })
}
