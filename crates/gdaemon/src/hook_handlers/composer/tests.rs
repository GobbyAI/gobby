use std::{
    future::{Future, poll_fn},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::Poll,
    time::Duration,
};

use chrono::{DateTime, Utc};
use gobby_agents::{
    host::{AttentionHost, NodeComposer, WakeEffect, WakeState, WakeTerminal},
    messaging::wake::{LiveWake, LiveWakeDispatcher, WakeRequest, WebChatWake},
    turn::provider_failure::current_provider_failure,
};
use gobby_core::{
    domain_error::DomainError,
    hook_ledger::{EpochScope, Ledger},
    postgres_pool::Pool,
    route_family::BoxFut,
};
use gobby_ingress::sessions::lookup::{BindingOrigin, BindingRow, bind_lookup_row};
use gobby_sessions::hook_rows::{HookContextUsage, HookMutationScope};
use gobby_workflows::event::{HookDecision, HookEventType, SessionSource};
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::{
    sync::{Notify, oneshot, watch},
    time::Instant,
};
use uuid::Uuid;

use super::provider_recovery::{RecoveryJobs, WakeBinding, wake_after_binding_check};
use super::worker_compact::{CompactContinuation, PostCompactTerminal, StartRuntime};
use crate::hook_handlers::{
    compaction::{
        CompactionEffect, CompactionPorts, CompactionSession, CompactionSessions, CompactionTarget,
        CompactionTerminal, post_compact,
    },
    session_start::{
        admission::{StartMode, StartRow, StartRowKind},
        materialize::{LifecycleRow, LifecycleScope, MaterializedStart},
        response::{
            StartEffect,
            context_variables::{UserProfileReader, prepare_context_loss},
            handle_session_start,
            native::NativeSessionStartResponse,
            startup_claim::ClaimOwner,
        },
    },
    stop::RecoveryAttempt,
    test_support::{event, with_hook_database},
};
use crate::lifecycle::worker_ops::{
    WorkerOps,
    tests::{Answer, rig},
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
            worker: &worker,
            deadline: Instant::now() + Duration::from_secs(3),
        };
        let runtime = StartRuntime {
            continuation: &continuation,
            resolve_model: &|_, _| None,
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

struct GrokSessions<'a>(&'a Pool);

impl CompactionSessions for GrokSessions<'_> {
    fn load(&self, target: CompactionTarget) -> CompactionEffect<'_, Option<CompactionSession>> {
        assert_eq!(target.id, SESSION);
        Box::pin(async {
            Ok(Some(CompactionSession {
                id: SESSION,
                machine_id: Some(MACHINE),
                project_id: Some(PROJECT),
                source: "grok".into(),
                external_id: EXTERNAL.into(),
                model: None,
                context_window: None,
                terminal_context: None,
            }))
        })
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
    fn record_submit(&self, _: CompactionTarget) -> CompactionEffect<'_> {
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

#[derive(Default)]
struct WakeWitness<'a> {
    reads: AtomicUsize,
    release: Option<&'a Notify>,
}

impl AttentionHost for WakeWitness<'_> {
    fn wake_state(&self, session: Uuid) -> BoxFut<'_, Result<Option<WakeState>, DomainError>> {
        assert_eq!(session, SESSION);
        Box::pin(async move {
            self.reads.fetch_add(1, Ordering::Relaxed);
            if let Some(release) = self.release {
                release.notified().await;
            }
            Ok(None)
        })
    }

    fn lock_terminal<'a>(&'a self, _: &'a str) -> BoxFut<'a, Option<Box<dyn WakeTerminal + 'a>>> {
        panic!("no live terminal belongs to this wake witness")
    }

    fn node_composer<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFut<'a, NodeComposer> {
        panic!("no owning node belongs to this wake witness")
    }

    fn wake_sdk<'a>(&'a self, _: Uuid, _: &'a str) -> BoxFut<'a, WakeEffect> {
        panic!("no SDK seat belongs to this wake witness")
    }

    fn record_wake(&self, _: Uuid, _: DateTime<Utc>) -> BoxFut<'_, ()> {
        panic!("this wake witness cannot deliver")
    }
}

impl WebChatWake for WakeWitness<'_> {
    fn wake_web_chat(&self, _: Uuid) -> BoxFut<'_, WakeEffect> {
        panic!("no web chat belongs to this wake witness")
    }
}

const COMPETING_WAKE: WakeRequest<'static> = WakeRequest {
    session: SESSION,
    prompt: "Competing wake.",
    require_unread: false,
    bypass_debounce: false,
};

async fn ensure_pending(mut wake: Pin<&mut impl Future>) -> anyhow::Result<()> {
    let pending = poll_fn(|cx| Poll::Ready(wake.as_mut().poll(cx).is_pending())).await;
    anyhow::ensure!(
        pending,
        "wake completed before the dispatcher lock was released"
    );
    Ok(())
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

async fn recovery_generation(pool: &Pool, binding: WakeBinding<'_>) -> anyhow::Result<Option<i64>> {
    let failure = current_provider_failure(
        pool,
        binding.session,
        binding.scope,
        binding.source,
        binding.external_id,
    )
    .await?;
    Ok(failure
        .filter(|failure| failure.terminal && failure.attempts == RECOVERY.attempts)
        .map(|failure| failure.generation))
}

#[test]
fn delayed_provider_recovery_uses_shared_wake_gate_and_rechecks_binding() -> anyhow::Result<()> {
    with_hook_database(async |pool| {
        seed(&pool, SessionSource::Claude).await?;
        seed_terminal_failure(&pool, RECOVERY.generation).await?;
        let dispatcher = Arc::new(LiveWakeDispatcher::default());
        let host = Arc::new(WakeWitness::default());
        let binding = || WakeBinding {
            session: SESSION,
            scope: SCOPE,
            source: "claude",
            external_id: EXTERNAL,
        };
        assert_eq!(
            recovery_generation(&pool, binding()).await?,
            Some(RECOVERY.generation)
        );
        let release = Notify::new();
        let competing = WakeWitness {
            release: Some(&release),
            ..WakeWitness::default()
        };
        let held = dispatcher.dispatch(&competing, &competing, COMPETING_WAKE);
        tokio::pin!(held);
        ensure_pending(held.as_mut()).await?;
        assert_eq!(competing.reads.load(Ordering::Relaxed), 1);
        let jobs = RecoveryJobs::new();
        let (send, result) = oneshot::channel();
        let (started, queued) = oneshot::channel();
        let (job_pool, job_dispatcher, job_host) = (
            Arc::clone(&pool),
            Arc::clone(&dispatcher),
            Arc::clone(&host),
        );
        jobs.schedule(Duration::from_millis(10), async move {
            let outcome = async {
                let wake = wake_after_binding_check(
                    &job_pool,
                    binding(),
                    job_dispatcher.as_ref(),
                    job_host.as_ref(),
                    job_host.as_ref(),
                    "Continue.",
                    RECOVERY,
                );
                tokio::pin!(wake);
                ensure_pending(wake.as_mut()).await?;
                let _ = started.send(());
                wake.await
            }
            .await;
            let _ = send.send(outcome);
        })?;
        queued.await?;
        pool.get()
            .await?
            .execute(
                "UPDATE sessions SET external_id = 'rebound' WHERE id = $1",
                &[&SESSION],
            )
            .await?;
        release.notify_one();
        assert!(matches!(
            held.await?,
            LiveWake::Failed(None, "session_not_found")
        ));

        assert!(
            result.await??.is_none(),
            "rebound session must not raise attention or wake"
        );
        assert_eq!(host.reads.load(Ordering::Relaxed), 0);
        let rebound = WakeBinding {
            external_id: "rebound",
            ..binding()
        };
        assert!(
            current_provider_failure(&pool, SESSION, SCOPE, "claude", EXTERNAL)
                .await?
                .is_none()
        );
        assert_eq!(
            recovery_generation(&pool, rebound).await?,
            Some(RECOVERY.generation)
        );
        let matched = wake_after_binding_check(
            &pool,
            rebound,
            dispatcher.as_ref(),
            host.as_ref(),
            host.as_ref(),
            "Continue.",
            RECOVERY,
        )
        .await?;
        assert!(matches!(
            matched,
            Some(LiveWake::Failed(None, "session_not_found"))
        ));
        assert_eq!(host.reads.load(Ordering::Relaxed), 1);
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
        let dispatcher = LiveWakeDispatcher::default();
        let host = WakeWitness::default();
        let release = Notify::new();
        let competing = WakeWitness {
            release: Some(&release),
            ..WakeWitness::default()
        };
        let held = dispatcher.dispatch(&competing, &competing, COMPETING_WAKE);
        tokio::pin!(held);
        ensure_pending(held.as_mut()).await?;
        assert_eq!(competing.reads.load(Ordering::Relaxed), 1);
        let binding = WakeBinding {
            session: SESSION,
            scope: SCOPE,
            source: "claude",
            external_id: EXTERNAL,
        };
        assert_eq!(
            recovery_generation(&pool, binding).await?,
            Some(RECOVERY.generation)
        );
        let wake = wake_after_binding_check(
            &pool,
            binding,
            &dispatcher,
            &host,
            &host,
            "Continue.",
            RECOVERY,
        );
        tokio::pin!(wake);
        ensure_pending(wake.as_mut()).await?;
        seed_terminal_failure(&pool, RECOVERY.generation + 1).await?;
        assert_eq!(
            recovery_generation(&pool, binding).await?,
            Some(RECOVERY.generation + 1)
        );
        release.notify_one();
        assert!(matches!(
            held.await?,
            LiveWake::Failed(None, "session_not_found")
        ));

        assert!(
            wake.await?.is_none(),
            "superseded failure must not raise attention or wake"
        );
        assert_eq!(host.reads.load(Ordering::Relaxed), 0);
        Ok(())
    })
}
