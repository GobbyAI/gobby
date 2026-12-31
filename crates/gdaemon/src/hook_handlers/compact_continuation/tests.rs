use std::{sync::Mutex, time::Duration};

use chrono::TimeDelta;
use gobby_agents::messaging::mailbox::{Message, WakeDispatcher, WakeOutcome};
use gobby_core::{
    domain_error::DomainError,
    postgres::connect_readwrite_without_grant,
    postgres_pool::PoolSettings,
    schema::{SchemaRunner, schema_identity},
};
use gobby_test_support::{
    database::start_migrated_run_database,
    hub_guard::{GuardMode, check_test_hub, database_url_for_tests},
};
use serde_json::{Value, json};

use super::*;

const USER: Uuid = Uuid::from_u128(701);
const SESSION: Uuid = Uuid::from_u128(702);
const SIBLING: Uuid = Uuid::from_u128(703);
const SCOPE: HookMutationScope = HookMutationScope {
    machine_id: Uuid::from_u128(704),
    project_id: Uuid::from_u128(705),
};
const FOREIGN: HookMutationScope = HookMutationScope {
    machine_id: Uuid::from_u128(706),
    project_id: Uuid::from_u128(707),
};
const MARKER: &str = "handoff_compact_continue_pending";

struct NoWake;

impl WakeDispatcher for NoWake {
    fn dispatch<'a>(
        &'a self,
        _: &'a [Message],
    ) -> BoxFut<'a, Result<Vec<WakeOutcome>, DomainError>> {
        Box::pin(async { panic!("fallback must only queue the self-message") })
    }
}

struct Proof(bool);

impl SameTerminal for Proof {
    fn pid(&self) -> u32 {
        123
    }

    fn verifies<'a>(&'a self, stored: &'a Value) -> BoxFut<'a, bool> {
        Box::pin(async move { self.0 && *stored == terminal_context() })
    }
}

fn terminal_context() -> Value {
    json!({"parent_pid": 123, "parent_create_time": 145.5, "tty": "/dev/fixture"})
}

struct Ports {
    changes: Mutex<Vec<String>>,
    jobs: Mutex<Vec<ContinuationJob>>,
    enqueued: tokio::sync::Notify,
    submitted: TypedDelivery,
    refuse_schedule: bool,
    has_pane: bool,
    refuse_send: bool,
    submit_started: Option<tokio::sync::Notify>,
    composer: Mutex<(Option<String>, Option<String>)>,
}

impl Default for Ports {
    fn default() -> Self {
        Self {
            changes: Mutex::new(Vec::new()),
            jobs: Mutex::new(Vec::new()),
            enqueued: tokio::sync::Notify::new(),
            submitted: TypedDelivery::ConfirmedBeforeAgent,
            refuse_schedule: false,
            has_pane: true,
            refuse_send: false,
            submit_started: None,
            composer: Mutex::new((Some("/compact".into()), Some("operator draft".into()))),
        }
    }
}

impl Ports {
    fn record(&self, entry: impl Into<String>) {
        self.changes.lock().expect("port trace").push(entry.into());
    }

    fn trace(&self) -> Vec<String> {
        self.changes.lock().expect("port trace").clone()
    }

    fn pop_job(&self) -> ContinuationJob {
        let mut jobs = self.jobs.lock().expect("scheduled jobs");
        assert_eq!(jobs.len(), 1);
        jobs.pop().expect("one accepted job")
    }

    async fn run_job(&self, stopping: bool) -> Effect<()> {
        let (_signal, shutdown) = watch::channel(stopping);
        self.pop_job().run(shutdown).await
    }
}

impl BoundaryWaiter for Ports {
    fn notify<'a>(
        &'a self,
        target: &'a Target,
        _: Option<&'a dyn SameTerminal>,
    ) -> BoxFut<'a, Effect<()>> {
        Box::pin(async move {
            assert_eq!(target.session_id, SESSION);
            self.record("boundary");
            Ok(())
        })
    }
}

impl Delivery for Ports {
    fn acknowledge_command<'a>(
        &'a self,
        _: &'a Target,
        command: &'static str,
    ) -> BoxFut<'a, Effect<bool>> {
        Box::pin(async move {
            if !self.has_pane {
                return Ok(false);
            }
            let mut composer = self.composer.lock().expect("fixture composer");
            if composer.0.as_deref() == Some(command) {
                composer.0 = None;
            }
            self.record(format!("ack {command}"));
            Ok(true)
        })
    }

    fn submit<'a>(&'a self, _: &'a Target, prompt: &'a str) -> BoxFut<'a, Effect<TypedDelivery>> {
        Box::pin(async move {
            self.record(format!("submit {prompt}"));
            if let Some(started) = &self.submit_started {
                started.notify_one();
                return std::future::pending().await;
            }
            if self.refuse_send {
                return Err(ContinuationError::Unavailable("send"));
            }
            Ok(self.submitted)
        })
    }
}

impl Scheduler for Ports {
    fn enqueue(&self, job: ContinuationJob) -> Effect<()> {
        self.record("enqueue");
        if self.refuse_schedule {
            return Err(ContinuationError::Unavailable("scheduler"));
        }
        self.jobs.lock().expect("scheduled jobs").push(job);
        self.enqueued.notify_one();
        Ok(())
    }
}

struct Fixture {
    pool: Arc<Pool>,
    mailbox: Arc<Mailbox>,
    now: DateTime<Utc>,
}

impl Fixture {
    fn owner(&self, ports: &Arc<Ports>) -> Owner {
        Owner::new(
            self.pool.clone(),
            self.mailbox.clone(),
            ports.clone(),
            ports.clone(),
            ports.clone(),
        )
    }

    fn marker(&self, prompt: &str) -> Value {
        json!({"created_at": self.now, "attempt_id": "fixture", "prompt": prompt})
    }

    async fn set(&self, id: Uuid, marker: Value) -> anyhow::Result<()> {
        self.pool
            .transaction(None, async |tx| {
                tx.execute(
                    "INSERT INTO session_variables(session_id, variables) VALUES ($1, $2)
                 ON CONFLICT(session_id) DO UPDATE SET variables = EXCLUDED.variables",
                    &[&id, &json!({(MARKER): marker, "fixture_unrelated": "keep"})],
                )
                .await?;
                Ok::<_, gobby_core::postgres_pool::TransactionError>(())
            })
            .await?;
        Ok(())
    }

    async fn get(&self, id: Uuid) -> anyhow::Result<Option<Value>> {
        let row = self
            .pool
            .get()
            .await?
            .query_opt(
                "SELECT variables FROM session_variables WHERE session_id = $1",
                &[&id],
            )
            .await?;
        let Some(row) = row else { return Ok(None) };
        let variables: Value = row.try_get("variables")?;
        assert_eq!(variables["fixture_unrelated"], "keep");
        Ok(variables.get(MARKER).cloned())
    }
}

fn target() -> Target {
    Target {
        session_id: SESSION,
        external_id: SESSION.to_string(),
        scope: SCOPE,
        source: SessionSource::Codex,
        compact: true,
    }
}

fn with_fixture<T>(test: impl AsyncFnOnce(Fixture) -> anyhow::Result<T>) -> anyhow::Result<T> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    anyhow::ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let identity = schema_identity();
    let db = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
        let pool = Arc::new(Pool::build(db.url(), PoolSettings {
            max_size: 4,
            application_name: "gobby-gdaemon-compact-continuation-fixture".into(),
            acquire_timeout: Duration::from_secs(5),
        })?);
        pool.transaction(None, async |tx| {
            tx.execute("INSERT INTO users(id,email,name,password_hash) VALUES ($1,'compact@example.invalid','Fixture','unused')", &[&USER]).await?;
            tx.execute("INSERT INTO machines(id,owner_user_id) VALUES ($1,$3),($2,$3)", &[&SCOPE.machine_id, &FOREIGN.machine_id, &USER]).await?;
            tx.execute("INSERT INTO projects(id,name) VALUES ($1,'fixture'),($2,'other')", &[&SCOPE.project_id, &FOREIGN.project_id]).await?;
            let rows = [
                (SESSION, SCOPE.machine_id, SCOPE.project_id),
                (SIBLING, SCOPE.machine_id, SCOPE.project_id),
                (Uuid::from_u128(708), SCOPE.machine_id, SCOPE.project_id),
                (Uuid::from_u128(709), SCOPE.machine_id, FOREIGN.project_id),
                (Uuid::from_u128(710), FOREIGN.machine_id, SCOPE.project_id),
            ];
            for (id, machine, project) in rows {
                tx.execute("INSERT INTO sessions(id,external_id,machine_id,project_id,source,session_type,status,terminal_context) VALUES ($1,$2,$3,$4,'codex','terminal','idle',$5)", &[&id,&id.to_string(),&machine,&project,&terminal_context()]).await?;
            }
            Ok::<_, gobby_core::postgres_pool::TransactionError>(())
        }).await?;
        test(Fixture { mailbox: Arc::new(Mailbox::new(pool.clone(), Arc::new(NoWake))), pool, now: Utc::now() }).await
    })
}

#[test]
fn concurrent_own_take_queues_one_job_and_one_self_message() -> anyhow::Result<()> {
    with_fixture(async |fixture| {
        let ports = Arc::new(Ports {
            submitted: TypedDelivery::SubmittedUnconfirmed,
            ..Ports::default()
        });
        let owner = fixture.owner(&ports);
        fixture
            .set(SESSION, fixture.marker("continue once"))
            .await?;
        let target = target();
        let (first, second) = tokio::join!(
            owner.schedule(&target, None, fixture.now),
            owner.schedule(&target, None, fixture.now),
        );
        assert!(matches!(
            (first?, second?),
            (Scheduled::Accepted, Scheduled::NoMarker) | (Scheduled::NoMarker, Scheduled::Accepted)
        ));
        assert_eq!(fixture.get(SESSION).await?, None);
        assert!(fixture.mailbox.pending(SESSION).await?.is_empty());
        ports.run_job(false).await?;
        let messages = fixture.mailbox.pending(SESSION).await?;
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].from_session, SESSION);
        assert_eq!(messages[0].content, "continue once");
        assert_eq!(
            messages[0].metadata.as_ref().expect("attempt metadata")["attempt_id"],
            "fixture"
        );
        assert_eq!(
            owner.schedule(&target, None, fixture.now).await?,
            Scheduled::NoMarker
        );
        assert_eq!(fixture.mailbox.pending(SESSION).await?.len(), 1);
        assert_eq!(fixture.get(SESSION).await?, None);
        Ok(())
    })
}

#[test]
fn stale_future_and_malformed_markers_are_consumed_without_enqueuing() -> anyhow::Result<()> {
    with_fixture(async |fixture| {
        let ports = Arc::new(Ports::default());
        let owner = fixture.owner(&ports);
        for marker in [
            json!({"created_at": fixture.now - TimeDelta::seconds(601)}),
            json!({"created_at": fixture.now + TimeDelta::seconds(1)}),
            json!({"created_at": "not-a-timestamp"}),
            json!(false),
        ] {
            fixture.set(SESSION, marker).await?;
            assert_eq!(
                owner.schedule(&target(), None, fixture.now).await?,
                Scheduled::NoMarker
            );
            assert_eq!(fixture.get(SESSION).await?, None);
        }
        assert_eq!(ports.trace(), ["boundary"; 4]);
        assert!(fixture.mailbox.pending(SESSION).await?.is_empty());
        Ok(())
    })
}

#[test]
fn unique_verified_sibling_continues_without_touching_foreign_rows() -> anyhow::Result<()> {
    with_fixture(async |fixture| {
        let ports = Arc::new(Ports::default());
        let owner = fixture.owner(&ports);
        let source_marker = fixture.marker("sibling prompt");
        fixture.set(SIBLING, source_marker.clone()).await?;
        for id in [Uuid::from_u128(709), Uuid::from_u128(710)] {
            fixture.set(id, source_marker.clone()).await?;
        }
        for proof in [None, Some(&Proof(false) as &dyn SameTerminal)] {
            assert_eq!(
                owner.schedule(&target(), proof, fixture.now).await?,
                Scheduled::NoMarker
            );
            assert_eq!(fixture.get(SIBLING).await?, Some(source_marker.clone()));
        }
        assert_eq!(
            owner
                .schedule(&target(), Some(&Proof(true)), fixture.now)
                .await?,
            Scheduled::Accepted
        );
        assert_eq!(fixture.get(SIBLING).await?, None);
        ports.run_job(false).await?;
        assert!(ports.trace().contains(&"submit sibling prompt".to_owned()));
        for id in [Uuid::from_u128(709), Uuid::from_u128(710)] {
            assert_eq!(fixture.get(id).await?, Some(source_marker.clone()));
        }
        Ok(())
    })
}

#[test]
fn ambiguous_verified_siblings_leave_both_markers_untouched() -> anyhow::Result<()> {
    with_fixture(async |fixture| {
        let ports = Arc::new(Ports::default());
        let owner = fixture.owner(&ports);
        let second = Uuid::from_u128(708);
        let source_marker = fixture.marker("do not select either");
        for id in [SIBLING, second] {
            fixture.set(id, source_marker.clone()).await?;
        }
        assert_eq!(
            owner
                .schedule(&target(), Some(&Proof(true)), fixture.now)
                .await?,
            Scheduled::NoMarker
        );
        assert_eq!(ports.trace(), ["boundary"]);
        for id in [SIBLING, second] {
            assert_eq!(fixture.get(id).await?, Some(source_marker.clone()));
        }
        Ok(())
    })
}

#[test]
fn noncompact_start_keeps_marker_and_does_not_notify_boundary() -> anyhow::Result<()> {
    with_fixture(async |fixture| {
        let ports = Arc::new(Ports::default());
        let owner = fixture.owner(&ports);
        let marker = fixture.marker("leave pending");
        fixture.set(SESSION, marker.clone()).await?;
        let target = Target {
            compact: false,
            ..target()
        };
        assert_eq!(
            owner.schedule(&target, None, fixture.now).await?,
            Scheduled::NoMarker
        );
        assert_eq!(fixture.get(SESSION).await?, Some(marker));
        assert!(ports.trace().is_empty());
        Ok(())
    })
}

#[test]
fn codex_immediately_takes_marker_and_schedules_after_ack() -> anyhow::Result<()> {
    with_fixture(async |fixture| {
        let ports = Arc::new(Ports::default());
        let owner = fixture.owner(&ports);
        fixture.set(SESSION, fixture.marker("next action")).await?;
        assert_eq!(
            owner.schedule(&target(), None, fixture.now).await?,
            Scheduled::Accepted
        );
        assert_eq!(fixture.get(SESSION).await?, None);
        assert_eq!(ports.trace(), ["boundary", "ack /compact", "enqueue"]);
        {
            let composer = ports.composer.lock().expect("fixture composer");
            assert_eq!(composer.0, None);
            assert_eq!(composer.1.as_deref(), Some("operator draft"));
        }
        ports.run_job(false).await?;
        assert_eq!(
            ports.trace().last().map(String::as_str),
            Some("submit next action")
        );
        assert!(fixture.mailbox.pending(SESSION).await?.is_empty());
        Ok(())
    })
}

#[test]
fn stale_readiness_leaves_a_newer_continuation_marker_untouched() -> anyhow::Result<()> {
    with_fixture(async |fixture| {
        let ports = Arc::new(Ports::default());
        let owner = fixture.owner(&ports);
        let mut marker = fixture.marker("continue the current attempt");
        marker["attempt_id"] = json!("current-attempt");
        fixture.set(SESSION, marker.clone()).await?;
        assert_eq!(
            owner
                .schedule_for_attempt(&target(), None, fixture.now, "older-attempt")
                .await?,
            Scheduled::NoMarker,
        );
        assert_eq!(fixture.get(SESSION).await?, Some(marker));
        assert!(ports.trace().is_empty());
        Ok(())
    })
}

struct HeldCompact(Arc<tokio::sync::Notify>);

impl Drop for HeldCompact {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

impl crate::hook_handoff_delivery::command::CompactComposer for HeldCompact {
    fn renew(&self) -> BoxFut<'_, crate::hook_handoff_delivery::command::Renewal> {
        Box::pin(async { crate::hook_handoff_delivery::command::Renewal::Renewed })
    }

    fn has_exact_command<'a>(&'a self, command: &'a str) -> BoxFut<'a, bool> {
        Box::pin(async move { command == "/compact" })
    }

    fn prepare<'a>(&'a self, _command: &'a str) -> BoxFut<'a, bool> {
        Box::pin(async { false })
    }

    fn wipe(&self) -> BoxFut<'_, bool> {
        Box::pin(async { false })
    }

    fn submit<'a>(
        &'a self,
        command: &'a str,
        enter_only: bool,
    ) -> BoxFut<'a, crate::hook_handoff_delivery::command::Submission> {
        use crate::hook_handoff_delivery::command::Submission;
        Box::pin(async move {
            if command == "/compact" && enter_only {
                Submission::Submitted
            } else {
                Submission::Refused
            }
        })
    }
}

async fn seed_compact_attempt(fixture: &Fixture) -> anyhow::Result<String> {
    let handoff = Uuid::new_v4();
    let attempt = handoff.simple().to_string();
    let next_steps = json!(["Continue fixture"]);
    fixture.pool.transaction(None, async |tx| {
        tx.execute(
            "INSERT INTO session_handoffs (id, session_id, payload_version, current_state,
                next_steps_json, what_was_accomplished_json, key_decisions_json,
                problems_encountered_json, what_didnt_work_json, blockers_json, notes_json,
                references_json, rendered_markdown, content_sha256, authored_at)
             VALUES ($1,$2,1,'fixture',$3,'[]','[]','[]','[]','[]','[]','[]','fixture',repeat('0',64),$4)",
            &[&handoff, &SESSION, &next_steps, &fixture.now],
        ).await?;
        tx.execute(
            "INSERT INTO session_variables (session_id, variables, updated_at) VALUES ($1,$2,$3)
             ON CONFLICT (session_id) DO UPDATE
                 SET variables = EXCLUDED.variables, updated_at = EXCLUDED.updated_at",
            &[&SESSION, &json!({"set_handoff_pending": {
                "attempt_id": attempt, "clear_session": false, "handoff_record_id": handoff,
            }, "_handoff_turn_end_pending": true, "fixture_unrelated": "keep"}), &fixture.now],
        ).await
    }).await?;
    Ok(attempt)
}

#[test]
fn shutdown_during_compact_preparation_keeps_attempt_reclaimable() -> anyhow::Result<()> {
    use gobby_core::bootstrap::RouteBackend;
    use gobby_sessions::handoff_dispatch::{
        ClaimSite, RecoveredCompact, claim_staged_compact, inspect_reclaimed_compact,
    };
    use gobby_terminals::family::{RouteLatch, WsRoutes};
    use tokio::sync::Notify;

    use crate::hook_handoff_delivery::{
        ContinuationTarget, Owner as DeliveryOwner, StagedDelivery,
        boundary::BoundaryBinding,
        command::{CompactComposer, InterruptFailure, Renewal, Submission},
    };

    #[derive(Default)]
    struct Preparing {
        started: Notify,
        stopped: Notify,
    }

    impl CompactComposer for Arc<Preparing> {
        fn renew(&self) -> BoxFut<'_, Renewal> {
            Box::pin(async { Renewal::Renewed })
        }

        fn has_exact_command<'a>(&'a self, _: &'a str) -> BoxFut<'a, bool> {
            Box::pin(async { false })
        }

        fn prepare<'a>(&'a self, _: &'a str) -> BoxFut<'a, bool> {
            Box::pin(async {
                self.started.notify_one();
                self.stopped.notified().await;
                false
            })
        }

        fn preparation_failure(&self) -> Option<InterruptFailure> {
            Some(InterruptFailure::Unconfirmed)
        }

        fn wipe(&self) -> BoxFut<'_, bool> {
            Box::pin(async { panic!("a stopped preparation must never wipe") })
        }

        fn submit<'a>(&'a self, _: &'a str, _: bool) -> BoxFut<'a, Submission> {
            Box::pin(async { panic!("a stopped preparation must never submit") })
        }
    }

    with_fixture(async move |fixture| {
        let attempt_id = seed_compact_attempt(&fixture).await?;
        let latch = RouteLatch::new(RouteBackend::Native, WsRoutes::Registered)?;
        let owner = DeliveryOwner::bind(&latch).expect("fixture native owner");
        let composer = Arc::new(Preparing::default());
        let delivery_composer = composer.clone();
        assert!(owner.schedule(
            fixture.pool.clone(),
            StagedDelivery {
                binding: BoundaryBinding {
                    session_id: SESSION,
                    machine_id: SCOPE.machine_id,
                    project_id: Some(SCOPE.project_id),
                    source: "codex".into(),
                    external_id: SESSION.to_string(),
                    process: None,
                },
                attempt_id: attempt_id.clone(),
                site: ClaimSite::Stop,
                composer: async { Some(delivery_composer) },
                observe_boundary: std::future::pending(),
                agy_observer: None,
                codex_readiness: None,
                continuation_owner: Arc::new(fixture.owner(&Arc::new(Ports::default()))),
                continuation_target: |_| async { None::<ContinuationTarget> },
                transcripts: None,
            },
        ));
        tokio::time::timeout(Duration::from_secs(5), composer.started.notified()).await?;
        tokio::join!(biased; owner.stop(), async { composer.stopped.notify_one() });

        let resumed = claim_staged_compact(
            &fixture.pool,
            SESSION,
            &attempt_id,
            Uuid::new_v4(),
            ClaimSite::Stop,
        )
        .await?
        .expect("the next daemon can still claim the staged compact");
        let started = resumed
            .reclaimed_dispatch_started_at
            .expect("the previous daemon claimed the attempt");
        assert!(matches!(
            inspect_reclaimed_compact(&fixture.pool, &resumed, started, None).await?,
            RecoveredCompact::Undispatched
        ));
        Ok(())
    })
}

#[test]
fn restart_recovers_dead_dispatch_and_unconfirmed_compact_without_a_draft() -> anyhow::Result<()> {
    use gobby_core::bootstrap::RouteBackend;
    use gobby_sessions::handoff_dispatch::{
        ClaimSite, claim_staged_compact, prepare_compact_continuation,
    };
    use gobby_terminals::family::{RouteLatch, WsRoutes};
    use tokio::sync::Notify;

    use crate::hook_handoff_delivery::{
        ContinuationTarget, Owner as DeliveryOwner, StagedDelivery,
        boundary::BoundaryBinding,
        command::{CompactComposer, Renewal, Submission},
    };

    #[derive(Default)]
    struct Composer {
        draft: Mutex<String>,
        submitted: Notify,
    }

    impl CompactComposer for Arc<Composer> {
        fn renew(&self) -> BoxFut<'_, Renewal> {
            Box::pin(async { Renewal::Renewed })
        }

        fn has_exact_command<'a>(&'a self, command: &'a str) -> BoxFut<'a, bool> {
            Box::pin(async move { self.draft.lock().unwrap().as_str() == command })
        }

        fn prepare<'a>(&'a self, _: &'a str) -> BoxFut<'a, bool> {
            Box::pin(async { false })
        }

        fn wipe(&self) -> BoxFut<'_, bool> {
            Box::pin(async { panic!("the recovered command requires Enter alone") })
        }

        fn submit<'a>(&'a self, command: &'a str, enter_only: bool) -> BoxFut<'a, Submission> {
            Box::pin(async move {
                assert!(enter_only);
                let mut draft = self.draft.lock().unwrap();
                assert_eq!(draft.as_str(), command);
                draft.clear();
                self.submitted.notify_one();
                Submission::Submitted
            })
        }
    }

    for expired in [false, true] {
        with_fixture(async move |fixture| {
            let attempt_id = seed_compact_attempt(&fixture).await?;
            let dead = claim_staged_compact(
                &fixture.pool,
                SESSION,
                &attempt_id,
                Uuid::new_v4(),
                ClaimSite::Stop,
            )
            .await?
            .expect("the old owner claimed the attempt");
            let connection = fixture.pool.get().await?;
            connection
                .execute(
                    "UPDATE sessions SET source = 'claude' WHERE id = $1",
                    &[&SESSION],
                )
                .await?;
            if expired {
                assert!(prepare_compact_continuation(&fixture.pool, &dead).await?);
                let stale = Utc::now() - TimeDelta::minutes(31);
                connection
                    .execute(
                        "UPDATE session_variables SET variables = jsonb_set(variables,
                         '{set_handoff_pending,dispatch_started_at}', to_jsonb($2::timestamptz))
                     WHERE session_id = $1",
                        &[&SESSION, &stale],
                    )
                    .await?;
                connection
                    .execute(
                        "UPDATE session_handoffs SET authored_at = $2 WHERE session_id = $1",
                        &[&SESSION, &stale],
                    )
                    .await?;
            }
            drop(connection);

            let composer = Arc::new(Composer::default());
            if !expired {
                *composer.draft.lock().unwrap() = CLAUDE_COMPACT.into();
            }
            let latch = RouteLatch::new(RouteBackend::Native, WsRoutes::Registered)?;
            let owner = DeliveryOwner::bind(&latch).expect("fixture native owner");
            let continuation = Arc::new(fixture.owner(&Arc::new(Ports::default())));
            owner
                .resume(
                    &fixture.pool,
                    SCOPE.machine_id,
                    None,
                    |session_id, attempt_id| {
                        assert_eq!(session_id, SESSION);
                        let composer = composer.clone();
                        std::future::ready(Some(StagedDelivery {
                            binding: BoundaryBinding {
                                session_id,
                                machine_id: SCOPE.machine_id,
                                project_id: Some(SCOPE.project_id),
                                source: "claude".into(),
                                external_id: SESSION.to_string(),
                                process: None,
                            },
                            attempt_id,
                            site: ClaimSite::Stop,
                            composer: async move {
                                assert!(
                                    !expired,
                                    "expired compact must never acquire the composer"
                                );
                                Some(composer)
                            },
                            observe_boundary: std::future::pending(),
                            agy_observer: None,
                            codex_readiness: None,
                            continuation_owner: continuation.clone(),
                            continuation_target: |_| async { None::<ContinuationTarget> },
                            transcripts: None,
                        }))
                    },
                )
                .await?;
            if !expired {
                tokio::time::timeout(Duration::from_secs(5), composer.submitted.notified()).await?;
            }
            owner.stop().await;

            let variables: Value = fixture
                .pool
                .get()
                .await?
                .query_one(
                    "SELECT variables FROM session_variables WHERE session_id = $1",
                    &[&SESSION],
                )
                .await?
                .get(0);
            assert!(variables.get("set_handoff_pending").is_none());
            assert_eq!(
                variables["failed_handoff_attempt"]["attempt_id"],
                attempt_id
            );
            if expired {
                assert!(variables.get("context_compact_handoff_result").is_none());
            } else {
                assert_eq!(
                    variables["context_compact_handoff_result"]["error_code"],
                    "compact_unconfirmed"
                );
            }
            assert!(composer.draft.lock().unwrap().is_empty());
            Ok(())
        })?;
    }
    Ok(())
}

/// #27667: every worker start resumes again, so one owner must type one attempt once.
#[test]
fn repeated_resumes_by_one_owner_submit_an_attempt_once() -> anyhow::Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use gobby_core::bootstrap::RouteBackend;
    use gobby_sessions::handoff_dispatch::ClaimSite;
    use gobby_terminals::family::{RouteLatch, WsRoutes};
    use tokio::sync::Notify;

    use crate::hook_handoff_delivery::{
        ContinuationTarget, Owner as DeliveryOwner, StagedDelivery,
        boundary::BoundaryBinding,
        command::{CompactComposer, Renewal, Submission},
    };

    #[derive(Default)]
    struct Composer {
        submissions: AtomicUsize,
        submitted: Notify,
    }

    impl CompactComposer for Arc<Composer> {
        fn renew(&self) -> BoxFut<'_, Renewal> {
            Box::pin(async { Renewal::Renewed })
        }

        fn has_exact_command<'a>(&'a self, _: &'a str) -> BoxFut<'a, bool> {
            Box::pin(async { true })
        }

        fn prepare<'a>(&'a self, _: &'a str) -> BoxFut<'a, bool> {
            Box::pin(async { false })
        }

        fn wipe(&self) -> BoxFut<'_, bool> {
            Box::pin(async { false })
        }

        fn submit<'a>(&'a self, _: &'a str, _: bool) -> BoxFut<'a, Submission> {
            Box::pin(async move {
                self.submissions.fetch_add(1, Ordering::SeqCst);
                self.submitted.notify_one();
                Submission::Submitted
            })
        }
    }

    with_fixture(async move |fixture| {
        seed_compact_attempt(&fixture).await?;
        fixture
            .pool
            .get()
            .await?
            .execute(
                "UPDATE sessions SET source = 'claude' WHERE id = $1",
                &[&SESSION],
            )
            .await?;
        let composer = Arc::new(Composer::default());
        let latch = RouteLatch::new(RouteBackend::Native, WsRoutes::Registered)?;
        let owner = DeliveryOwner::bind(&latch).expect("fixture native owner");
        let continuation = Arc::new(fixture.owner(&Arc::new(Ports::default())));
        // The first two rounds race for one staged attempt; the third finds it dispatched.
        for wait in [false, true, false] {
            owner
                .resume(
                    &fixture.pool,
                    SCOPE.machine_id,
                    None,
                    |session_id, attempt_id| {
                        let composer = composer.clone();
                        std::future::ready(Some(StagedDelivery {
                            binding: BoundaryBinding {
                                session_id,
                                machine_id: SCOPE.machine_id,
                                project_id: Some(SCOPE.project_id),
                                source: "claude".into(),
                                external_id: SESSION.to_string(),
                                process: None,
                            },
                            attempt_id,
                            site: ClaimSite::Stop,
                            composer: async move { Some(composer) },
                            observe_boundary: std::future::pending(),
                            agy_observer: None,
                            codex_readiness: None,
                            continuation_owner: continuation.clone(),
                            continuation_target: |_| async { None::<ContinuationTarget> },
                            transcripts: None,
                        }))
                    },
                )
                .await?;
            if wait {
                tokio::time::timeout(Duration::from_secs(5), composer.submitted.notified()).await?;
            }
        }
        owner.stop().await;
        assert_eq!(composer.submissions.load(Ordering::SeqCst), 1);
        Ok(())
    })
}

#[derive(Clone, Copy)]
enum AgyCompactOutcome {
    Boundary,
    EmptyConversation,
    Cancelled,
    MissingBoundary,
    Refused,
}

fn exercise_held_agy_compact(
    outcome: AgyCompactOutcome,
    submitted: TypedDelivery,
) -> anyhow::Result<Option<Uuid>> {
    use gobby_core::bootstrap::RouteBackend;
    use gobby_sessions::{
        handoff_dispatch::{ClaimSite, claim_staged_compact, fail_staged_compact},
        handoff_read::{HandoffRead, get_handoff},
    };
    use gobby_terminals::family::{RouteLatch, WsRoutes};
    use tokio::{sync::Notify, time::timeout};

    use crate::hook_handoff_delivery::{
        ContinuationTarget, Owner as DeliveryOwner, StagedDelivery, agy,
        boundary::{BoundaryBinding, TerminalProcess},
    };

    with_fixture(async move |fixture| {
        fixture
            .pool
            .get()
            .await?
            .execute(
                "UPDATE sessions SET source = 'agy' WHERE id = $1",
                &[&SESSION],
            )
            .await?;
        let stale_claim = if matches!(outcome, AgyCompactOutcome::MissingBoundary) {
            let earlier = seed_compact_attempt(&fixture).await?;
            let claim = claim_staged_compact(
                &fixture.pool,
                SESSION,
                &earlier,
                Uuid::new_v4(),
                ClaimSite::Stop,
            )
            .await?
            .expect("fixture earlier same-session attempt can be claimed");
            assert!(
                fail_staged_compact(&fixture.pool, &claim, "dispatch_failed", "fixture retry")
                    .await?
            );
            Some(claim)
        } else {
            None
        };
        let attempt_id = seed_compact_attempt(&fixture).await?;
        let latch = RouteLatch::new(RouteBackend::Native, WsRoutes::Registered)?;
        let owner = DeliveryOwner::bind(&latch).expect("fixture native owner");
        let ports = Arc::new(Ports {
            submitted,
            ..Ports::default()
        });
        let composer_requested = Arc::new(Notify::new());
        let allow_composer = Arc::new(Notify::new());
        let released = Arc::new(Notify::new());
        let observe_attempt = Arc::new(Notify::new());
        let allow_observation = Arc::new(Notify::new());
        let composer = {
            let requested = composer_requested.clone();
            let allowed = allow_composer.clone();
            let composer = HeldCompact(released.clone());
            async move {
                requested.notify_one();
                allowed.notified().await;
                (!matches!(outcome, AgyCompactOutcome::Refused)).then_some(composer)
            }
        };
        let binding = BoundaryBinding {
            session_id: SESSION,
            machine_id: SCOPE.machine_id,
            project_id: Some(SCOPE.project_id),
            source: "agy".to_owned(),
            external_id: SESSION.to_string(),
            process: Some(TerminalProcess {
                terminal_id: SESSION,
                pid: 123,
                started_at: 145.5,
            }),
        };
        let observation = {
            let observed = observe_attempt.clone();
            let allowed = allow_observation.clone();
            let mut binding = binding.clone();
            let attempt_id = attempt_id.clone();
            agy::Observer::fixture(Box::pin(async move {
                allowed.notified().await;
                let outcome = match outcome {
                    AgyCompactOutcome::Boundary => agy::Outcome::Boundary,
                    AgyCompactOutcome::EmptyConversation => agy::Outcome::EmptyConversation,
                    AgyCompactOutcome::Cancelled => agy::Outcome::Cancelled,
                    AgyCompactOutcome::MissingBoundary => {
                        binding
                            .process
                            .as_mut()
                            .expect("fixture process")
                            .started_at -= 1.0;
                        agy::Outcome::Boundary
                    }
                    AgyCompactOutcome::Refused => agy::Outcome::MissingBoundary,
                };
                observed.notify_one();
                agy::Observation {
                    binding,
                    attempt_id,
                    outcome,
                }
            }))
        };
        let first_read = || {
            get_handoff(
                &fixture.pool,
                Some(SESSION),
                HandoffRead::default(),
                None,
                None,
            )
        };

        assert!(owner.schedule(
            fixture.pool.clone(),
            StagedDelivery {
                binding: binding.clone(),
                attempt_id: attempt_id.clone(),
                site: ClaimSite::Stop,
                composer,
                observe_boundary: std::future::pending(),
                agy_observer: Some(observation),
                codex_readiness: None,
                continuation_owner: Arc::new(fixture.owner(&ports)),
                continuation_target: |session_id| async move {
                    (session_id == SESSION).then(|| ContinuationTarget {
                        target: Target {
                            source: SessionSource::Agy,
                            ..target()
                        },
                        proof: None,
                    })
                },
                transcripts: None,
            }
        ));
        let deadline = Duration::from_secs(5);
        timeout(deadline, composer_requested.notified())
            .await
            .expect("AGY delivery must reach the hosted composer");
        assert!(!owner.notify_compact(&fixture.pool, &binding).await?);
        assert_eq!(first_read().await?["found"], false);
        assert!(
            ports.trace().is_empty(),
            "held composer must remain untouched"
        );

        allow_composer.notify_one();
        timeout(deadline, released.notified()).await?;
        assert_eq!(first_read().await?["found"], false);
        assert!(
            ports.trace().is_empty(),
            "no continuation before the boundary"
        );
        let mut wrong_source = binding.clone();
        wrong_source.source = "codex".to_owned();
        assert!(!owner.notify_compact(&fixture.pool, &wrong_source).await?);
        if let Some(stale) = stale_claim {
            assert_eq!(stale.session_id, binding.session_id);
            assert_ne!(stale.attempt_id, attempt_id);
            assert!(owner.boundary.has_submitted(SESSION).await);
            let accepted = owner
                .boundary
                .confirm_observed(&stale, |_, _| async { Ok::<_, DomainError>(true) })
                .await?;
            assert!(
                !accepted,
                "the earlier same-session attempt cannot confirm the armed one"
            );
            assert_eq!(first_read().await?["found"], false);
            assert!(ports.trace().is_empty());
        }
        if !matches!(outcome, AgyCompactOutcome::Refused) {
            allow_observation.notify_one();
            timeout(deadline, observe_attempt.notified()).await?;
        }

        if matches!(outcome, AgyCompactOutcome::Boundary) {
            timeout(deadline, ports.enqueued.notified()).await?;
            assert!(
                !owner.notify_compact(&fixture.pool, &binding).await?,
                "a duplicate completion must be rejected while the owner is live"
            );
            assert_eq!(ports.trace(), ["ack /compact", "enqueue"]);
            ports.run_job(false).await?;
            assert_eq!(
                ports.trace(),
                [
                    "ack /compact",
                    "enqueue",
                    "submit Call `get_handoff()` on `gobby-sessions`."
                ],
                "a confirmed AGY boundary must schedule exactly one retrieval-only continuation"
            );
            assert!(fixture.mailbox.pending(SESSION).await?.is_empty());
            let (left, right) = tokio::join!(first_read(), first_read());
            let reads = [left?, right?];
            assert_eq!(reads.iter().filter(|read| read["found"] == true).count(), 1);
            assert!(reads.iter().any(|read| read["handoff"] == "fixture"));
            owner.stop().await;
        } else {
            owner.stop().await;
            assert!(!owner.notify_compact(&fixture.pool, &binding).await?);
            assert!(ports.trace().is_empty(), "idle without a compact boundary");
            assert_eq!(first_read().await?["found"], false);
            let expected = match outcome {
                AgyCompactOutcome::Refused => "dispatch_failed",
                AgyCompactOutcome::EmptyConversation => "compact_empty_conversation",
                AgyCompactOutcome::Cancelled => "compact_cancelled",
                AgyCompactOutcome::MissingBoundary => "compact_unconfirmed",
                AgyCompactOutcome::Boundary => unreachable!(),
            };
            let failure: Option<String> = fixture
                .pool
                .get()
                .await?
                .query_one(
                    "SELECT variables -> 'context_compact_handoff_result' ->> 'error_code'
                 FROM session_variables WHERE session_id = $1",
                    &[&SESSION],
                )
                .await?
                .get(0);
            assert_eq!(failure.as_deref(), Some(expected));
        }
        let receipt = fixture.pool.get().await?.query_opt(
            "SELECT continuation_session_id FROM session_handoff_deliveries WHERE attempt_id = $1",
            &[&attempt_id],
        ).await?;
        Ok(receipt.map(|row| row.get(0)))
    })
}

#[test]
fn agy_continues_once_after_receipt_and_hold() -> anyhow::Result<()> {
    for submitted in [
        TypedDelivery::ConfirmedBeforeAgent,
        TypedDelivery::SubmittedUnconfirmed,
    ] {
        assert_eq!(
            exercise_held_agy_compact(AgyCompactOutcome::Boundary, submitted)?,
            Some(SESSION)
        );
    }
    Ok(())
}

#[test]
fn agy_compact_boundary_is_bound_to_the_attempt() -> anyhow::Result<()> {
    assert_eq!(
        exercise_held_agy_compact(
            AgyCompactOutcome::MissingBoundary,
            TypedDelivery::ConfirmedBeforeAgent,
        )?,
        None
    );
    Ok(())
}

#[test]
fn agy_idle_without_compact_keeps_handoff_unconsumed() -> anyhow::Result<()> {
    for outcome in [
        AgyCompactOutcome::Refused,
        AgyCompactOutcome::EmptyConversation,
        AgyCompactOutcome::Cancelled,
    ] {
        assert_eq!(
            exercise_held_agy_compact(outcome, TypedDelivery::ConfirmedBeforeAgent)?,
            None
        );
    }
    Ok(())
}

#[test]
fn staged_owner_releases_hold_then_waits_for_receipt_and_codex_readiness() -> anyhow::Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};

    use gobby_core::bootstrap::RouteBackend;
    use gobby_sessions::handoff_dispatch::ClaimSite;
    use gobby_terminals::family::{RouteLatch, WsRoutes};
    use tokio::{sync::Notify, time::timeout};

    use crate::hook_handoff_delivery::{
        ContinuationTarget, Owner as DeliveryOwner, StagedDelivery, boundary::BoundaryBinding,
        watch::Readiness,
    };

    with_fixture(async |fixture| {
        let attempt = seed_compact_attempt(&fixture).await?;
        let latch = RouteLatch::new(RouteBackend::Native, WsRoutes::Registered)?;
        let owner = DeliveryOwner::bind(&latch).expect("fixture native owner");
        let ports = Arc::new(Ports::default());
        let released = Arc::new(Notify::new());
        let readiness_checked = Arc::new(Notify::new());
        let ready = Arc::new(AtomicBool::new(false));
        let binding = BoundaryBinding {
            session_id: SESSION,
            machine_id: SCOPE.machine_id,
            project_id: Some(SCOPE.project_id),
            source: "codex".to_owned(),
            external_id: SESSION.to_string(),
            process: None,
        };
        let composer = HeldCompact(released.clone());
        let observe_ready = ready.clone();
        let observe_checked = readiness_checked.clone();
        assert!(owner.schedule(
            fixture.pool.clone(),
            StagedDelivery {
                binding: binding.clone(),
                attempt_id: attempt.clone(),
                site: ClaimSite::Stop,
                composer: async move { Some(composer) },
                observe_boundary: std::future::pending::<bool>(),
                agy_observer: None,
                codex_readiness: Some(Box::new(move || {
                    observe_checked.notify_one();
                    let outcome = if observe_ready.load(Ordering::Acquire) {
                        Readiness::Ready
                    } else {
                        Readiness::Waiting
                    };
                    Box::pin(std::future::ready(outcome))
                })),
                continuation_owner: Arc::new(fixture.owner(&ports)),
                continuation_target: |session_id| async move {
                    (session_id == SESSION).then(|| ContinuationTarget {
                        target: target(),
                        proof: None,
                    })
                },
                transcripts: None,
            }
        ));
        let deadline = Duration::from_secs(5);
        timeout(deadline, released.notified()).await?;
        assert!(ports.trace().is_empty());
        assert!(owner.notify_compact(&fixture.pool, &binding).await?);
        timeout(deadline, readiness_checked.notified()).await?;
        assert_eq!(
            fixture
                .get(SESSION)
                .await?
                .expect("marker awaits readiness")["attempt_id"],
            attempt
        );
        assert!(ports.trace().is_empty());
        ready.store(true, Ordering::Release);
        timeout(deadline, ports.enqueued.notified()).await?;
        owner.stop().await;
        assert!(!owner.notify_compact(&fixture.pool, &binding).await?);
        assert_eq!(fixture.get(SESSION).await?, None);
        assert_eq!(ports.trace(), ["ack /compact", "enqueue"]);
        ports.run_job(false).await?;
        assert_eq!(ports.trace().len(), 3);
        Ok(())
    })
}

#[test]
fn claude_acknowledges_the_exact_guided_compact() -> anyhow::Result<()> {
    let command = "/compact Gobby saved a structured handoff. Skip the recap. Keep only essential \
         user instructions, active holds and unsaved state. If the handoff is unavailable, \
         stay paused.";
    let trace = guided_acknowledgement_trace(SessionSource::Claude, command)?;
    assert_eq!(trace, ["boundary", &format!("ack {command}"), "enqueue"]);
    Ok(())
}

#[test]
fn droid_acknowledges_the_exact_guided_compress() -> anyhow::Result<()> {
    let command = "/compress Gobby saved a structured handoff. Skip the recap. Keep only essential \
         user instructions, active holds and unsaved state. If the handoff is unavailable, \
         stay paused.";
    let trace = guided_acknowledgement_trace(SessionSource::Droid, command)?;
    assert_eq!(trace, ["boundary", &format!("ack {command}"), "enqueue"]);
    Ok(())
}

fn guided_acknowledgement_trace(
    source: SessionSource,
    command: &str,
) -> anyhow::Result<Vec<String>> {
    with_fixture(async |fixture| {
        let ports = Arc::new(Ports {
            composer: Mutex::new((Some(command.into()), Some("operator draft".into()))),
            ..Ports::default()
        });
        let owner = fixture.owner(&ports);
        let target = Target { source, ..target() };
        fixture
            .pool
            .get()
            .await?
            .execute(
                "UPDATE sessions SET source = $2 WHERE id = $1",
                &[&target.session_id, &target.source.as_str()],
            )
            .await?;
        fixture
            .set(SESSION, fixture.marker("guided compact"))
            .await?;
        assert_eq!(
            owner.schedule(&target, None, fixture.now).await?,
            Scheduled::Accepted
        );
        let composer = ports.composer.lock().expect("fixture composer");
        assert_eq!(composer.0, None);
        assert_eq!(composer.1.as_deref(), Some("operator draft"));
        Ok(ports.trace())
    })
}

#[test]
fn failed_send_or_not_sent_queues_the_default_once() -> anyhow::Result<()> {
    with_fixture(async |fixture| {
        for (refuse_send, attempt) in [(true, "send-error"), (false, "not-sent")] {
            let ports = Arc::new(Ports {
                submitted: TypedDelivery::NotSent,
                refuse_send,
                ..Ports::default()
            });
            let owner = fixture.owner(&ports);
            let mut marker = fixture.marker("  ");
            marker["attempt_id"] = json!(attempt);
            fixture.set(SESSION, marker).await?;
            assert_eq!(
                owner.schedule(&target(), None, fixture.now).await?,
                Scheduled::Accepted
            );
            let before = fixture.mailbox.pending(SESSION).await?.len();
            ports.run_job(false).await?;
            let messages = fixture.mailbox.pending(SESSION).await?;
            assert_eq!(messages.len(), before + 1);
            assert!(messages.iter().any(|message| {
                message
                    .metadata
                    .as_ref()
                    .is_some_and(|metadata| metadata["attempt_id"] == attempt)
                    && message
                        .content
                        .starts_with("Call `get_handoff()` on `gobby-sessions`")
            }));
            assert_eq!(
                ports
                    .trace()
                    .iter()
                    .filter(|event| event.starts_with("submit "))
                    .count(),
                1
            );
            assert_eq!(fixture.get(SESSION).await?, None);
        }
        Ok(())
    })
}

#[test]
fn missing_live_pane_restores_the_source_without_ack_or_enqueue() -> anyhow::Result<()> {
    with_fixture(async |fixture| {
        let ports = Arc::new(Ports {
            has_pane: false,
            ..Ports::default()
        });
        let owner = fixture.owner(&ports);
        let marker = fixture.marker("restore missing pane");
        fixture.set(SIBLING, marker.clone()).await?;
        assert_eq!(
            owner
                .schedule(&target(), Some(&Proof(true)), fixture.now)
                .await?,
            Scheduled::NoMarker
        );
        assert_eq!(ports.trace(), ["boundary"]);
        assert_eq!(fixture.get(SIBLING).await?, Some(marker));
        assert_eq!(fixture.get(SESSION).await?, None);
        assert!(fixture.mailbox.pending(SESSION).await?.is_empty());
        Ok(())
    })
}

#[test]
fn scheduling_refusal_restores_original_source_without_queuing() -> anyhow::Result<()> {
    with_fixture(async |fixture| {
        let ports = Arc::new(Ports {
            refuse_schedule: true,
            ..Ports::default()
        });
        let owner = fixture.owner(&ports);
        let marker = fixture.marker("restore sibling exactly");
        fixture.set(SIBLING, marker.clone()).await?;
        assert!(matches!(
            owner
                .schedule(&target(), Some(&Proof(true)), fixture.now)
                .await,
            Err(ContinuationError::Unavailable("scheduler"))
        ));
        assert_eq!(fixture.get(SIBLING).await?, Some(marker));
        assert_eq!(fixture.get(SESSION).await?, None);
        assert!(fixture.mailbox.pending(SESSION).await?.is_empty());
        Ok(())
    })
}

#[test]
fn shutdown_restores_taken_marker_without_overwriting_newer_work() -> anyhow::Result<()> {
    with_fixture(async |fixture| {
        let ports = Arc::new(Ports::default());
        let owner = fixture.owner(&ports);
        let marker = fixture.marker("first attempt");
        fixture.set(SESSION, marker.clone()).await?;
        assert_eq!(
            owner.schedule(&target(), None, fixture.now).await?,
            Scheduled::Accepted
        );
        ports.run_job(true).await?;
        assert_eq!(fixture.get(SESSION).await?, Some(marker));
        assert_eq!(
            owner.schedule(&target(), None, fixture.now).await?,
            Scheduled::Accepted
        );
        let newer = json!({"created_at": fixture.now, "attempt_id":"newer", "prompt":"keep it"});
        fixture.set(SESSION, newer.clone()).await?;
        ports.run_job(true).await?;
        assert_eq!(fixture.get(SESSION).await?, Some(newer));
        assert!(fixture.mailbox.pending(SESSION).await?.is_empty());
        Ok(())
    })
}

#[test]
fn shutdown_during_submit_queues_the_target_without_restoring_the_source() -> anyhow::Result<()> {
    with_fixture(async |fixture| {
        let ports = Arc::new(Ports {
            submit_started: Some(tokio::sync::Notify::new()),
            ..Ports::default()
        });
        let owner = fixture.owner(&ports);
        fixture
            .set(SIBLING, fixture.marker("possibly typed"))
            .await?;
        assert_eq!(
            owner
                .schedule(&target(), Some(&Proof(true)), fixture.now)
                .await?,
            Scheduled::Accepted
        );

        let job = ports.pop_job();
        let started = ports.submit_started.as_ref().expect("submit signal");
        let (shutdown, stop) = watch::channel(false);
        let (result, signaled) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(job.run(stop), async {
                started.notified().await;
                shutdown.send(true)
            })
        })
        .await?;
        signaled?;
        result?;

        assert_eq!(fixture.get(SIBLING).await?, None);
        assert_eq!(fixture.get(SESSION).await?, None);
        assert!(fixture.mailbox.pending(SIBLING).await?.is_empty());
        let messages = fixture.mailbox.pending(SESSION).await?;
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].from_session, SESSION);
        assert_eq!(messages[0].content, "possibly typed");
        assert_eq!(
            messages[0].metadata.as_ref().expect("attempt metadata")["attempt_id"],
            "fixture"
        );
        Ok(())
    })
}

#[test]
fn stale_own_marker_leaves_a_fresh_verified_sibling_eligible() -> anyhow::Result<()> {
    with_fixture(async |fixture| {
        let ports = Arc::new(Ports::default());
        let owner = fixture.owner(&ports);
        let mut stale = fixture.marker("expired prompt");
        stale["created_at"] = json!(fixture.now - TimeDelta::seconds(601));
        fixture.set(SESSION, stale).await?;
        fixture
            .set(SIBLING, fixture.marker("fresh sibling prompt"))
            .await?;
        let target = target();
        let proof = Proof(true);
        assert_eq!(
            owner.schedule(&target, Some(&proof), fixture.now).await?,
            Scheduled::Accepted
        );
        assert_eq!(fixture.get(SESSION).await?, None);
        assert_eq!(fixture.get(SIBLING).await?, None);
        assert_eq!(
            owner.schedule(&target, Some(&proof), fixture.now).await?,
            Scheduled::NoMarker
        );
        ports.run_job(false).await?;
        assert_eq!(
            ports.trace().last().map(String::as_str),
            Some("submit fresh sibling prompt")
        );
        assert!(fixture.mailbox.pending(SESSION).await?.is_empty());
        Ok(())
    })
}

struct FailedBoundary(Arc<Ports>);

impl BoundaryWaiter for FailedBoundary {
    fn notify<'a>(
        &'a self,
        _: &'a Target,
        _: Option<&'a dyn SameTerminal>,
    ) -> BoxFut<'a, Effect<()>> {
        Box::pin(async move {
            self.0.record("boundary failed");
            Err(ContinuationError::Unavailable("boundary notice"))
        })
    }
}

#[test]
fn failed_boundary_notice_still_schedules_the_continuation_once() -> anyhow::Result<()> {
    with_fixture(async |fixture| {
        let ports = Arc::new(Ports::default());
        let owner = Owner::new(
            fixture.pool.clone(),
            fixture.mailbox.clone(),
            Arc::new(FailedBoundary(ports.clone())),
            ports.clone(),
            ports.clone(),
        );
        fixture
            .set(SESSION, fixture.marker("continue after notice error"))
            .await?;
        assert_eq!(
            owner.schedule(&target(), None, fixture.now).await?,
            Scheduled::Accepted
        );
        assert_eq!(fixture.get(SESSION).await?, None);
        ports.run_job(false).await?;
        assert_eq!(
            ports.trace(),
            [
                "boundary failed",
                "ack /compact",
                "enqueue",
                "submit continue after notice error"
            ]
        );
        assert!(fixture.mailbox.pending(SESSION).await?.is_empty());
        Ok(())
    })
}

#[test]
fn fallback_refuses_a_target_that_changed_project_during_submit() -> anyhow::Result<()> {
    let pending = pending_after_target_change(async |pool| {
        let changed = pool
            .get()
            .await?
            .execute(
                "UPDATE sessions SET project_id = $2 WHERE id = $1",
                &[&SESSION, &FOREIGN.project_id],
            )
            .await?;
        Ok(changed)
    })?;
    assert!(pending.is_empty());
    Ok(())
}

#[test]
fn fallback_refuses_a_target_that_changed_external_id_during_submit() -> anyhow::Result<()> {
    let pending = pending_after_target_change(async |pool| {
        let changed = pool
            .get()
            .await?
            .execute(
                "UPDATE sessions SET external_id = $2 WHERE id = $1",
                &[&SESSION, &"different-provider-session"],
            )
            .await?;
        Ok(changed)
    })?;
    assert!(pending.is_empty());
    Ok(())
}

fn pending_after_target_change(
    change: impl AsyncFnOnce(&Pool) -> anyhow::Result<u64>,
) -> anyhow::Result<Vec<Message>> {
    with_fixture(async |fixture| {
        let ports = Arc::new(Ports {
            submit_started: Some(tokio::sync::Notify::new()),
            ..Ports::default()
        });
        let owner = fixture.owner(&ports);
        fixture
            .set(SIBLING, fixture.marker("settled terminal prompt"))
            .await?;
        assert_eq!(
            owner
                .schedule(&target(), Some(&Proof(true)), fixture.now)
                .await?,
            Scheduled::Accepted
        );

        let job = ports.pop_job();
        let started = ports.submit_started.as_ref().expect("submit signal");
        let (shutdown, stop) = watch::channel(false);
        let (result, moved) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(job.run(stop), async {
                started.notified().await;
                let changed = change(&fixture.pool).await?;
                shutdown.send(true)?;
                Ok::<_, anyhow::Error>(changed)
            })
        })
        .await?;
        assert_eq!(moved?, 1);
        result?;
        assert_eq!(fixture.get(SIBLING).await?, None);
        assert_eq!(fixture.get(SESSION).await?, None);
        assert!(fixture.mailbox.pending(SIBLING).await?.is_empty());
        Ok(fixture.mailbox.pending(SESSION).await?)
    })
}

#[test]
fn rotated_or_expired_target_does_not_take_any_marker() -> anyhow::Result<()> {
    with_fixture(async |fixture| {
        let ports = Arc::new(Ports::default());
        let owner = fixture.owner(&ports);
        let target = target();
        let own = fixture.marker("new target's prompt");
        let sibling = fixture.marker("existing sibling prompt");
        fixture.set(SIBLING, sibling.clone()).await?;
        for (external_id, status) in [
            ("replaced-provider-id", "idle"),
            (target.external_id.as_str(), "expired"),
        ] {
            fixture
                .pool
                .get()
                .await?
                .execute(
                    "UPDATE sessions SET external_id = $2, status = $3 WHERE id = $1",
                    &[&SESSION, &external_id, &status],
                )
                .await?;
            fixture.set(SESSION, own.clone()).await?;
            assert_eq!(
                owner
                    .schedule(&target, Some(&Proof(true)), fixture.now)
                    .await?,
                Scheduled::NoMarker
            );
            assert_eq!(fixture.get(SESSION).await?, Some(own.clone()));
            assert_eq!(fixture.get(SIBLING).await?, Some(sibling.clone()));
        }
        assert_eq!(ports.trace(), ["boundary", "boundary"]);
        assert!(fixture.mailbox.pending(SESSION).await?.is_empty());
        Ok(())
    })
}

#[test]
fn shutdown_does_not_restore_to_a_rotated_source_row() -> anyhow::Result<()> {
    with_fixture(async |fixture| {
        let ports = Arc::new(Ports::default());
        let owner = fixture.owner(&ports);
        fixture
            .set(SIBLING, fixture.marker("earlier sibling prompt"))
            .await?;
        assert_eq!(
            owner
                .schedule(&target(), Some(&Proof(true)), fixture.now)
                .await?,
            Scheduled::Accepted
        );
        assert_eq!(fixture.get(SIBLING).await?, None);
        fixture
            .pool
            .get()
            .await?
            .execute(
                "UPDATE sessions SET external_id = $2 WHERE id = $1",
                &[&SIBLING, &"different-sibling-provider-id"],
            )
            .await?;

        ports.run_job(true).await?;
        assert_eq!(fixture.get(SIBLING).await?, None);
        assert_eq!(fixture.get(SESSION).await?, None);
        assert_eq!(ports.trace(), ["boundary", "ack /compact", "enqueue"]);
        assert!(fixture.mailbox.pending(SESSION).await?.is_empty());
        Ok(())
    })
}
