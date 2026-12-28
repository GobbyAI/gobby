use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use chrono::{DateTime, Utc};
use gobby_core::{
    hook_ledger::{EpochScope, Ledger},
    postgres_pool::Pool,
    write_fence::WriteFence,
};
use gobby_ingress::sessions::lookup::{BindingOrigin, BindingRow, bind_lookup_row};
use gobby_sessions::hook_rows::{HookContextUsage, HookMutationScope};
use gobby_workflows::event::{HookDecision, HookEventType, SessionSource};
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::{
    sync::{oneshot, watch},
    time::Instant,
};
use uuid::Uuid;

use super::provider_recovery::{RecoveryJobs, WakeBinding, recovery_admitted};
use super::worker_compact::{
    CatalogModels, CompactContinuation, PostCompactTerminal, StartRuntime,
};
use crate::hook_handlers::{
    compaction::{
        CompactionEffect, CompactionPorts, CompactionSession, CompactionSessions, CompactionTarget,
        CompactionTerminal, post_compact,
    },
    session_start::{
        admission::{StartMode, StartRow, StartRowKind},
        materialize::{LifecycleRow, LifecycleScope, MaterializedStart, RowAdmission},
        response::{
            StartEffect,
            context_variables::{UserProfileReader, prepare_context_loss},
            handle_session_start,
            native::{NativeSessionStartResponse, SessionStartRuntime},
            startup_claim::ClaimOwner,
        },
    },
    stop::RecoveryAttempt,
    test_support::{event, with_hook_database},
};
use crate::lifecycle::worker_ops::{
    WorkerOps,
    tests::{
        Answer, Loss, behind_a_full_queue, call_around_loss, call_behind_a_full_queue, call_ops,
        fill_queue, leased_pool, rig, settle,
    },
};

const SESSION: Uuid = Uuid::from_u128(26581);
const NEIGHBOR: Uuid = Uuid::from_u128(26582);
const MACHINE: Uuid = Uuid::from_u128(26583);
const PROJECT: Uuid = Uuid::from_u128(26584);
const SCOPE: HookMutationScope = HookMutationScope {
    machine_id: MACHINE,
    project_id: PROJECT,
};
const EXTERNAL: &str = "settled-provider-session";

fn row(source: SessionSource) -> StartRow {
    StartRow {
        id: SESSION,
        external_id: EXTERNAL.into(),
        machine_id: MACHINE,
        project_id: PROJECT,
        source,
        kind: StartRowKind::Terminal,
        status: Some("active".into()),
    }
}

async fn seed(pool: &Pool, source: SessionSource) -> anyhow::Result<()> {
    let db = pool.get().await?;
    let user = Uuid::from_u128(26585);
    db.execute("INSERT INTO users (id, email, name, password_hash) VALUES ($1, 'composer@example.invalid', 'Fixture', 'unused')", &[&user]).await?;
    db.execute(
        "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
        &[&MACHINE, &user],
    )
    .await?;
    db.execute(
        "INSERT INTO projects (id, name) VALUES ($1, 'fixture')",
        &[&PROJECT],
    )
    .await?;
    let source = source.as_str();
    for (id, external) in [(SESSION, EXTERNAL), (NEIGHBOR, "other-provider-session")] {
        db.execute("INSERT INTO sessions (id, external_id, machine_id, project_id, source, session_type, status)
                    VALUES ($1, $2, $3, $4, $5, 'terminal', 'active')", &[&id, &external, &MACHINE, &PROJECT, &source]).await?;
        db.execute("INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
            &[&id, &json!({"handoff_source":"compact", "compact_notification_started_at":"retained", "unrelated":7})]).await?;
    }
    Ok(())
}

async fn variables(pool: &Pool, id: Uuid) -> anyhow::Result<Value> {
    Ok(pool
        .get()
        .await?
        .query_one(
            "SELECT variables FROM session_variables WHERE session_id = $1",
            &[&id],
        )
        .await?
        .get(0))
}

fn frame(source: SessionSource) -> (String, Value) {
    (
        "consume_and_schedule_handoff_compact_continuation".into(),
        json!({"session_id": SESSION, "machine_id": MACHINE, "project_id": PROJECT,
            "source": source.as_str(), "external_id": EXTERNAL}),
    )
}

struct Profile;

impl UserProfileReader for Profile {
    fn read(&self) -> StartEffect<'_, String> {
        Box::pin(async { Ok(String::new()) })
    }
}

#[test]
fn confirmed_session_start_worker_failure_completes_without_fallback() -> anyhow::Result<()> {
    with_hook_database(async |pool| {
        seed(&pool, SessionSource::Droid).await?;
        let rig = rig([Answer::Error("op_failed", "fixture worker refused")]);
        let (_sender, attached) = watch::channel(Some(rig.ops.clone()));
        let worker = WorkerOps::new(attached);
        let continuation = CompactContinuation {
            pool: &pool,
            worker: &worker,
            deadline: Instant::now() + Duration::from_secs(3),
        };
        let runtime = StartRuntime {
            continuation: &continuation,
            models: CatalogModels(&pool),
        };
        let directory = tempfile::tempdir()?;
        let ledger = Ledger::new(directory.path().join("inbox"));
        let ports = NativeSessionStartResponse {
            pool: &pool,
            profile: &Profile,
            runtime: &runtime,
            ledger: &ledger,
            epoch_scope: EpochScope::Local,
            received_at: OffsetDateTime::UNIX_EPOCH,
            deadline: std::time::Instant::now() + Duration::from_secs(60),
            claim_owner: ClaimOwner::New("fixture-owner"),
            active_task: None,
            tdd_skill: None,
            observers: None,
        };
        let mut delivery = event(HookEventType::SessionStart);
        delivery.source = SessionSource::Droid;
        delivery.session_id = "unsettled-provider-envelope".into();
        let scope = LifecycleScope {
            machine: MACHINE,
            project: PROJECT,
            verified_precreated: None,
            verified_resume: None,
            verified_compact: None,
        };
        let ready = MaterializedStart::Ready {
            row: Box::new(LifecycleRow {
                identity: row(SessionSource::Droid),
                parent_id: None,
                agent_run_id: None,
                transcript_path: None,
                terminal_context: None,
                admission: RowAdmission::Live,
            }),
            mode: StartMode::Compact,
            pre_created: false,
        };

        let response = handle_session_start(&mut delivery, &scope, ready, &ports).await?;
        let persisted = variables(&pool, SESSION).await?;

        assert_eq!(response.decision, HookDecision::Allow);
        assert_eq!(delivery.session_id, EXTERNAL);
        assert_eq!(persisted["handoff_source"], "compact");
        assert_eq!(rig.worker.frames(), [frame(SessionSource::Droid)]);
        Ok(())
    })
}

fn grok_session() -> CompactionSession {
    CompactionSession {
        id: SESSION,
        machine_id: Some(MACHINE),
        project_id: Some(PROJECT),
        source: "grok".into(),
        external_id: EXTERNAL.into(),
        model: None,
        context_window: None,
        terminal_context: None,
    }
}

struct GrokSessions<'a>(&'a Pool);

impl CompactionSessions for GrokSessions<'_> {
    fn load(&self, target: CompactionTarget) -> CompactionEffect<'_, Option<CompactionSession>> {
        assert_eq!(target.id, SESSION);
        Box::pin(async { Ok(Some(grok_session())) })
    }

    fn set_awaiting_handoff(&self, _: CompactionTarget) -> CompactionEffect<'_, bool> {
        panic!("post-compact cannot set awaiting handoff")
    }

    fn reset_context_usage<'a>(
        &'a self,
        _: CompactionTarget,
        _: HookContextUsage<'a>,
    ) -> CompactionEffect<'a, bool> {
        Box::pin(async { Ok(true) })
    }

    fn prepare_context_loss(&self, target: CompactionTarget) -> CompactionEffect<'_> {
        assert_eq!(target.id, SESSION);
        Box::pin(async { prepare_context_loss(self.0, &row(SessionSource::Grok)).await })
    }

    fn stamp_compact_notification(
        &self,
        target: CompactionTarget,
        _: DateTime<Utc>,
    ) -> CompactionEffect<'_> {
        assert_eq!(target.id, SESSION);
        Box::pin(async { Ok(()) })
    }

    fn reset_agent_context(&self, _: CompactionTarget) -> CompactionEffect<'_> {
        Box::pin(async { Ok(()) })
    }

    fn clear_queued_context(&self, _: CompactionTarget) -> CompactionEffect<'_> {
        Box::pin(async { Ok(()) })
    }

    fn restore_task_context(&self, _: CompactionTarget) -> CompactionEffect<'_> {
        Box::pin(async { Ok(()) })
    }
}

#[derive(Default)]
struct TerminalWitness(AtomicUsize);

impl CompactionTerminal for TerminalWitness {
    fn record_submit(&self, _: CompactionTarget, _: DateTime<Utc>) -> CompactionEffect<'_> {
        panic!("post-compact cannot submit terminal input")
    }

    fn watch_codex_compact(&self, _: CompactionTarget) -> CompactionEffect<'_> {
        panic!("Grok post-compact cannot watch for a Codex boundary")
    }

    fn notify_compact_boundary<'a>(
        &'a self,
        _: CompactionTarget,
        _: &'a CompactionSession,
    ) -> CompactionEffect<'a> {
        Box::pin(async { Ok(()) })
    }

    fn continue_handoff<'a>(
        &'a self,
        _: CompactionTarget,
        _: &'a CompactionSession,
    ) -> CompactionEffect<'a> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { Ok(()) })
    }
}

async fn grok_delivery(
    pool: &Pool,
    terminal: &dyn CompactionTerminal,
) -> anyhow::Result<HookDecision> {
    let mut delivery = event(HookEventType::PostCompact);
    delivery.source = SessionSource::Grok;
    delivery.session_id = EXTERNAL.into();
    delivery
        .data
        .insert("machine_id".into(), json!(Uuid::nil()));
    let bound = bind_lookup_row(
        &mut delivery,
        EpochScope::Local,
        &MACHINE.to_string(),
        Some(BindingRow {
            id: SESSION.to_string(),
            machine_id: Some(MACHINE.to_string()),
            project_id: PROJECT.to_string(),
            source: SessionSource::Grok.as_str().to_owned(),
            external_id: EXTERNAL.into(),
            session_type: "terminal".into(),
            terminal_context: None,
        }),
        BindingOrigin::Ordinary,
    )
    .ok_or_else(|| anyhow::anyhow!("bind admitted PostCompact row"))?;
    let sessions = GrokSessions(pool);
    let ports = CompactionPorts {
        bound: Some(&bound),
        scope: SCOPE,
        shutting_down: false,
        now: DateTime::<Utc>::UNIX_EPOCH,
        attention: None,
        sessions: Some(&sessions),
        terminal: Some(terminal),
        summaries: None,
    };
    Ok(post_compact(&mut delivery, &ports).await?.decision)
}

#[test]
fn grok_post_compact_worker_failure_completes_without_fallback() -> anyhow::Result<()> {
    with_hook_database(async |pool| {
        seed(&pool, SessionSource::Grok).await?;
        let rig = rig([Answer::Error("op_failed", "fixture worker refused")]);
        let (_sender, attached) = watch::channel(Some(rig.ops.clone()));
        let worker = WorkerOps::new(attached);
        let continuation = CompactContinuation {
            pool: &pool,
            worker: &worker,
            deadline: Instant::now() + Duration::from_secs(3),
        };
        let witness = TerminalWitness::default();
        let terminal = PostCompactTerminal {
            continuation: &continuation,
            terminal: &witness,
        };

        assert_eq!(grok_delivery(&pool, &terminal).await?, HookDecision::Allow);
        assert_eq!(witness.0.load(Ordering::Relaxed), 0);
        assert_eq!(rig.worker.frames(), [frame(SessionSource::Grok)]);
        Ok(())
    })
}

#[test]
fn grok_post_compact_consumes_marker_for_admitted_session_only() -> anyhow::Result<()> {
    with_hook_database(async |pool| {
        seed(&pool, SessionSource::Grok).await?;
        let admitted_before = variables(&pool, SESSION).await?;
        let neighbor_before = variables(&pool, NEIGHBOR).await?;
        let mut stale = row(SessionSource::Grok);
        stale.external_id = "stale-provider-session".into();

        prepare_context_loss(&pool, &stale).await?;
        assert_eq!(variables(&pool, SESSION).await?, admitted_before);
        assert_eq!(
            grok_delivery(&pool, &TerminalWitness::default()).await?,
            HookDecision::Allow
        );

        let mut expected = admitted_before;
        expected.as_object_mut().unwrap().remove("handoff_source");
        assert_eq!(variables(&pool, SESSION).await?, expected);
        assert_eq!(variables(&pool, NEIGHBOR).await?, neighbor_before);
        Ok(())
    })
}

const RECOVERY: RecoveryAttempt = RecoveryAttempt {
    session: SESSION,
    generation: 8,
    attempts: 2,
};

async fn seed_terminal_failure(pool: &Pool, generation: i64) -> anyhow::Result<()> {
    let entry = format!("session:{SESSION}");
    let payload = json!({"turn_lifecycle": {
        "generation": generation, "turn_state": "terminal", "provider_error": {
            "generation": generation, "attempts": RECOVERY.attempts, "error_type": "server_error",
            "message": "Synthetic provider failure", "retryable": true
        }
    }});
    pool.get()
        .await?
        .execute(
            "INSERT INTO attention_states (entry_id, session_id, attention_id, payload)
         VALUES ($1, $2, $1, $3) ON CONFLICT (entry_id) DO UPDATE SET payload = EXCLUDED.payload",
            &[&entry, &SESSION.to_string(), &payload],
        )
        .await?;
    Ok(())
}

const ADMITTED: WakeBinding<'static> = WakeBinding {
    session: SESSION,
    scope: SCOPE,
    source: "claude",
    external_id: EXTERNAL,
};

#[test]
fn delayed_provider_recovery_rechecks_its_binding() -> anyhow::Result<()> {
    with_hook_database(async |pool| {
        seed(&pool, SessionSource::Claude).await?;
        seed_terminal_failure(&pool, RECOVERY.generation).await?;
        assert!(recovery_admitted(&pool, ADMITTED, RECOVERY).await?);
        pool.get()
            .await?
            .execute(
                "UPDATE sessions SET external_id = 'rebound' WHERE id = $1",
                &[&SESSION],
            )
            .await?;

        let jobs = RecoveryJobs::new();
        let (send, result) = oneshot::channel();
        let job_pool = Arc::clone(&pool);
        jobs.schedule(Duration::from_millis(10), async move {
            let _ = send.send(recovery_admitted(&job_pool, ADMITTED, RECOVERY).await);
        })?;
        assert!(!result.await??, "a rebound session admits no resume");
        let rebound = WakeBinding {
            external_id: "rebound",
            ..ADMITTED
        };
        assert!(recovery_admitted(&pool, rebound, RECOVERY).await?);
        let neighbor = RecoveryAttempt {
            session: NEIGHBOR,
            ..RECOVERY
        };
        assert!(!recovery_admitted(&pool, rebound, neighbor).await?);
        jobs.shutdown().await;
        assert!(jobs.schedule(Duration::ZERO, async {}).is_err());
        Ok(())
    })
}

#[test]
fn delayed_provider_recovery_refuses_superseded_failure() -> anyhow::Result<()> {
    with_hook_database(async |pool| {
        seed(&pool, SessionSource::Claude).await?;
        seed_terminal_failure(&pool, RECOVERY.generation).await?;
        assert!(recovery_admitted(&pool, ADMITTED, RECOVERY).await?);
        seed_terminal_failure(&pool, RECOVERY.generation + 1).await?;
        assert!(!recovery_admitted(&pool, ADMITTED, RECOVERY).await?);
        let current = RecoveryAttempt {
            generation: RECOVERY.generation + 1,
            ..RECOVERY
        };
        assert!(recovery_admitted(&pool, ADMITTED, current).await?);
        Ok(())
    })
}

fn started() -> LifecycleRow {
    LifecycleRow {
        identity: row(SessionSource::Droid),
        parent_id: None,
        agent_run_id: None,
        transcript_path: None,
        terminal_context: None,
        admission: RowAdmission::Live,
    }
}

#[tokio::test(start_paused = true)]
async fn a_compact_continuation_sends_no_frame_after_the_lease_is_lost() {
    let started = started();
    for loss in [None].into_iter().chain(Loss::ALL.map(Some)) {
        let rig = rig([
            Answer::Held(Value::Null),
            Answer::Reply(json!({"scheduled": true})),
        ]);
        let (pool, fence) = leased_pool();
        let worker = WorkerOps::new(watch::channel(Some(rig.ops.clone())).1);
        let continuation = CompactContinuation {
            pool: &pool,
            worker: &worker,
            deadline: Instant::now() + Duration::from_secs(5),
        };
        let runtime = StartRuntime {
            continuation: &continuation,
            models: CatalogModels(&pool),
        };

        let call = runtime.schedule_compact_continuation(&started);
        let (scheduled, sent) = call_around_loss(&rig, (&pool, &fence), loss, call).await;

        assert_eq!(scheduled.is_ok(), loss.is_none(), "{loss:?}");
        assert_eq!(
            sent.len(),
            usize::from(loss.is_none()),
            "{loss:?}: {sent:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn each_compact_continuation_waits_for_a_place_and_sends_one_frame() {
    let started = started();
    let target = CompactionTarget {
        id: SESSION,
        scope: SCOPE,
    };
    let session = grok_session();
    let witness = TerminalWitness::default();
    for post_compact in [false, true] {
        let rig = rig(behind_a_full_queue([Answer::Reply(
            json!({"scheduled": true}),
        )]));
        let (pool, _fence) = leased_pool();
        let worker = WorkerOps::new(watch::channel(Some(rig.ops.clone())).1);
        let continuation = CompactContinuation {
            pool: &pool,
            worker: &worker,
            deadline: Instant::now() + Duration::from_secs(30),
        };
        let runtime = StartRuntime {
            continuation: &continuation,
            models: CatalogModels(&pool),
        };
        let terminal = PostCompactTerminal {
            continuation: &continuation,
            terminal: &witness,
        };

        let call = async {
            if post_compact {
                terminal.continue_handoff(target, &session).await
            } else {
                runtime.schedule_compact_continuation(&started).await
            }
        };
        let (scheduled, sent) = call_behind_a_full_queue(&rig, || {}, call).await;

        assert!(scheduled.is_ok(), "post-compact {post_compact}");
        let source = if post_compact {
            SessionSource::Grok
        } else {
            SessionSource::Droid
        };
        let (op, params) = frame(source);
        assert_eq!(sent, [op], "post-compact {post_compact}");
        let last = rig.worker.frames().pop();
        assert_eq!(last.map(|(_, sent)| sent), Some(params));
    }
}

/// `None` keeps the queue full. The other cases end the wait although a place comes free.
#[tokio::test(start_paused = true)]
async fn a_compact_continuation_that_gets_no_place_in_time_or_authority_sends_no_frame() {
    let started = started();
    for end in [None, Some("lost"), Some("replaced"), Some("stop")] {
        let rig = rig(behind_a_full_queue([]));
        let (pool, fence) = leased_pool();
        let worker = WorkerOps::new(watch::channel(Some(rig.ops.clone())).1);
        let continuation = CompactContinuation {
            pool: &pool,
            worker: &worker,
            deadline: Instant::now() + Duration::from_secs(30),
        };
        let runtime = StartRuntime {
            continuation: &continuation,
            models: CatalogModels(&pool),
        };
        let call = runtime.schedule_compact_continuation(&started);

        let (scheduled, sent) = if let Some(end) = end {
            let then = || match end {
                "lost" => fence.mark_lost(),
                "replaced" => pool.rebind_fence(WriteFence::new("compactreplacement", 2)),
                _ => rig.stop.set(),
            };
            call_behind_a_full_queue(&rig, then, call).await
        } else {
            fill_queue(&rig).await;
            let start = Instant::now();
            let answer = call.await;
            assert_eq!(start.elapsed(), Duration::from_secs(5));
            rig.worker.release();
            settle().await;
            (answer, call_ops(&rig))
        };

        assert!(scheduled.is_err(), "{end:?}");
        assert_eq!(sent, Vec::<String>::new(), "{end:?}");
    }
}
