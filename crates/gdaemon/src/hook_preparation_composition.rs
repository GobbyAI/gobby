//! Dormant owner composition for admitted hook session preparation.

use std::path::Path;

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_ingress::{
    pipeline::DispatchError,
    sessions::{
        coordinator::{StartupKey, StartupMark, StartupRegistration},
        lookup::{BindingRow, BoundSession},
        preparation::{PreparationEffect, PreparationOwner, SelectedSession, Selection},
    },
};
use gobby_sessions::{
    activity_pulse::ActivityPulse, ports::AutomaticTerminalRepair, processor::Processor,
};
use gobby_workflows::{
    engine::tool_class::ToolClassPolicy,
    event::{HookDecision, HookEvent, HookEventType, HookResponse},
};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::front_door::hook_runtime::observer_host::ComposedObserverReads;
use crate::hook_preparation::HookPreparationOwner;

/// Combines the scoped Sessions owner with the caller's remaining preparation effects.
pub struct ComposedPreparationOwner<'a> {
    sessions: HookPreparationOwner<'a>,
    remaining: &'a dyn PreparationOwner,
    receipt_inbox: Option<&'a Path>,
    automatic_terminal_repair: Option<&'a dyn AutomaticTerminalRepair>,
    activity_pulse: Option<&'a ActivityPulse>,
    machine_ingress: bool,
    native_binding_reads: Option<&'a ComposedObserverReads>,
}

impl<'a> ComposedPreparationOwner<'a> {
    pub fn new(sessions: HookPreparationOwner<'a>, remaining: &'a dyn PreparationOwner) -> Self {
        Self {
            sessions,
            remaining,
            receipt_inbox: None,
            automatic_terminal_repair: None,
            activity_pulse: None,
            machine_ingress: false,
            native_binding_reads: None,
        }
    }

    pub(crate) fn with_receipt_inbox(mut self, inbox: Option<&'a Path>) -> Self {
        self.receipt_inbox = inbox;
        self
    }

    /// Bind the shared transcript processor for verified local associations.
    pub fn with_processor(mut self, processor: &'a Processor) -> Self {
        self.sessions.attach_processor(processor);
        self
    }

    /// Bind the daemon's process-local activity handle for this hook composition.
    pub fn with_activity_pulse(mut self, pulse: &'a ActivityPulse) -> Self {
        self.activity_pulse = Some(pulse);
        self
    }

    /// Enable existing-machine refresh for admitted hooks in this composition.
    pub fn with_machine_ingress(mut self) -> Self {
        self.machine_ingress = true;
        self
    }

    pub(crate) fn with_native_binding_reconciliation(
        mut self,
        reads: &'a ComposedObserverReads,
    ) -> Self {
        self.native_binding_reads = Some(reads);
        self
    }

    /// Supply the owner of automatic native terminal repair.
    pub fn with_automatic_terminal_repair(
        mut self,
        repair: &'a dyn AutomaticTerminalRepair,
    ) -> Self {
        self.automatic_terminal_repair = Some(repair);
        self
    }
}

impl StartupRegistration for ComposedPreparationOwner<'_> {
    fn read_mark<'a>(
        &'a self,
        key: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<StartupMark>, DispatchError>> {
        self.sessions.read_mark(key)
    }

    fn register<'a>(
        &'a self,
        key: StartupKey<'a>,
        event: &'a HookEvent,
        mark: Option<StartupMark>,
    ) -> BoxFut<'a, Result<BindingRow, DispatchError>> {
        self.sessions.register(key, event, mark)
    }

    fn delete_mark<'a>(&'a self, key: StartupKey<'a>) -> BoxFut<'a, Result<(), DispatchError>> {
        self.sessions.delete_mark(key)
    }
}

impl PreparationOwner for ComposedPreparationOwner<'_> {
    fn select<'a>(
        &'a self,
        event: &'a HookEvent,
        scope: EpochScope,
        how: Selection<'a>,
    ) -> BoxFut<'a, Result<SelectedSession, DispatchError>> {
        self.sessions.select(event, scope, how)
    }

    fn effect<'a>(
        &'a self,
        event: &'a mut HookEvent,
        scope: EpochScope,
        session: Option<&'a BoundSession>,
        effect: PreparationEffect,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        if effect == PreparationEffect::SettleReceipts
            && event.event_type == HookEventType::BeforeTool
            && let (Some(inbox), Some(session)) = (self.receipt_inbox, session)
        {
            return Box::pin(self.sessions.settle_receipts(inbox, scope, session));
        }
        if let (PreparationEffect::ActivityPulse, Some(pulse), Some(session)) =
            (effect, self.activity_pulse, session)
        {
            return Box::pin(self.sessions.record_activity_pulse(scope, session, pulse));
        }
        if let (
            PreparationEffect::ReconcileNativeBindings,
            EpochScope::Local,
            Some(reads),
            Some(session),
        ) = (effect, scope, self.native_binding_reads, session)
        {
            return Box::pin(async move {
                let abandoned = match Uuid::parse_str(&session.row().id) {
                    Ok(id) => reads.reconcile_native_bindings(id, event).await,
                    Err(_) => None,
                };
                if event.event_type == HookEventType::AfterTool && abandoned != Some(false) {
                    // Unavailable completion is insufficient for adoption or validation credit.
                    return Ok(Some(HookResponse {
                        decision: HookDecision::Allow,
                        ..Default::default()
                    }));
                }
                Ok(None)
            });
        }
        match effect {
            PreparationEffect::MachineIngress if self.machine_ingress => {
                Box::pin(self.sessions.record_machine_ingress(event, scope))
            }
            PreparationEffect::BackfillTerminal
            | PreparationEffect::RecoverCompact
            | PreparationEffect::ReviveExpired
            | PreparationEffect::EnrichTaskContext => {
                self.sessions.effect(event, scope, session, effect)
            }
            PreparationEffect::RecheckTranscript if self.sessions.has_processor() => {
                self.sessions.effect(event, scope, session, effect)
            }
            _ => self.remaining.effect(event, scope, session, effect),
        }
    }

    fn reconcile<'a>(&'a self, event: &'a mut HookEvent) -> BoxFut<'a, Result<(), DispatchError>> {
        self.remaining.reconcile(event)
    }

    fn repair_codex_seat<'a>(
        &'a self,
        event: &'a mut HookEvent,
        session: &'a BoundSession,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        let Some(repair) = self.automatic_terminal_repair else {
            return self.remaining.repair_codex_seat(event, session);
        };
        Box::pin(async move {
            self.sessions.repair_codex_seat(session, repair).await?;
            Ok(None)
        })
    }

    fn record_post_compact<'a>(
        &'a self,
        event: &'a HookEvent,
        parent_id: Uuid,
        received_at: OffsetDateTime,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(
            self.sessions
                .record_post_compact(event, parent_id, received_at),
        )
    }

    fn tool_classes<'a>(
        &'a self,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<ToolClassPolicy, DispatchError>> {
        self.remaining.tool_classes(event)
    }
}

#[cfg(test)]
pub(crate) use tests::test_processor;

#[cfg(test)]
mod activity_machine_tests;
#[cfg(test)]
mod compact_recovery_tests;

#[cfg(test)]
mod native_bindings_tests;

#[cfg(test)]
mod native_bindings_rebind_tests;

#[cfg(test)]
mod tests {
    use std::{
        path::PathBuf,
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };

    use chrono::{DateTime, Utc};
    use gobby_core::{
        domain_error::DomainError,
        postgres::connect_readwrite_without_grant,
        postgres_pool::{Pool, PoolSettings},
        schema::{SchemaRunner, schema_identity},
    };
    use gobby_ingress::{
        pipeline::ordering::SessionPreparation,
        sessions::{
            coordinator::SessionCoordinator,
            lookup::TerminalChecks,
            managed::{FinalizationFailure, ManagedRunOwner, ManagedRunState},
            preparation::CoordinatedPreparation,
        },
    };
    use gobby_sessions::{
        hook_rows::HookRows,
        model::SessionRow,
        mutate::StatusSink,
        processor::{LiveLedger, ProcessorEvent, ProcessorHost, ProcessorSession, QuotaSignal},
    };
    use gobby_test_support::{
        database::{RunDatabase, start_migrated_run_database},
        hub_guard::{GuardMode, check_test_hub, database_url_for_tests},
    };
    use gobby_workflows::{
        engine::driver::PassProject,
        event::{HookEventType, SessionSource},
    };
    use serde_json::json;
    use time::OffsetDateTime;
    use uuid::Uuid;

    use super::*;

    pub(super) const MACHINE: Uuid = Uuid::from_u128(102);
    pub(super) const PROJECT: Uuid = Uuid::from_u128(103);
    const MANAGED_RUN: Uuid = Uuid::from_u128(104);
    pub(super) const LIVE: Uuid = Uuid::from_u128(105);
    const STALE: Uuid = Uuid::from_u128(106);
    pub(super) const STOP: Uuid = Uuid::from_u128(107);
    const END: Uuid = Uuid::from_u128(108);

    #[derive(Default)]
    struct RecordedTerminalRepair(Mutex<Vec<SessionRow>>);

    impl AutomaticTerminalRepair for RecordedTerminalRepair {
        fn repair<'a>(&'a self, session: &'a SessionRow) -> BoxFut<'a, Result<(), DomainError>> {
            Box::pin(async move {
                self.0.lock().unwrap().push(session.clone());
                Ok(())
            })
        }
    }

    #[derive(Default)]
    pub(super) struct RemainingEffects {
        calls: Mutex<Vec<PreparationEffect>>,
        pub(super) allow: bool,
    }

    impl StartupRegistration for RemainingEffects {
        fn read_mark<'a>(
            &'a self,
            _key: StartupKey<'a>,
        ) -> BoxFut<'a, Result<Option<StartupMark>, DispatchError>> {
            panic!("startup marks belong to the Sessions owner")
        }

        fn register<'a>(
            &'a self,
            _key: StartupKey<'a>,
            _event: &'a HookEvent,
            _mark: Option<StartupMark>,
        ) -> BoxFut<'a, Result<BindingRow, DispatchError>> {
            panic!("startup registration belongs to the Sessions owner")
        }

        fn delete_mark<'a>(
            &'a self,
            _key: StartupKey<'a>,
        ) -> BoxFut<'a, Result<(), DispatchError>> {
            panic!("startup marks belong to the Sessions owner")
        }
    }

    impl PreparationOwner for RemainingEffects {
        fn select<'a>(
            &'a self,
            _event: &'a HookEvent,
            _scope: EpochScope,
            _how: Selection<'a>,
        ) -> BoxFut<'a, Result<SelectedSession, DispatchError>> {
            panic!("scoped selection belongs to the Sessions owner")
        }

        fn effect<'a>(
            &'a self,
            _event: &'a mut HookEvent,
            _scope: EpochScope,
            _session: Option<&'a BoundSession>,
            effect: PreparationEffect,
        ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
            self.calls.lock().unwrap().push(effect);
            Box::pin(async move {
                if self.allow {
                    return Ok(None);
                }
                match effect {
                    PreparationEffect::SettleReceipts => Err(DispatchError::CallerScopeRefused),
                    _ => Err(DispatchError::SeamUnavailable),
                }
            })
        }

        fn reconcile<'a>(
            &'a self,
            _event: &'a mut HookEvent,
        ) -> BoxFut<'a, Result<(), DispatchError>> {
            panic!("prepare does not reconcile")
        }

        fn tool_classes<'a>(
            &'a self,
            _event: &'a HookEvent,
        ) -> BoxFut<'a, Result<ToolClassPolicy, DispatchError>> {
            panic!("prepare does not read tool classes")
        }
    }

    pub(super) struct GateChecks;

    impl TerminalChecks for GateChecks {
        fn recorded_process_is_alive<'a>(&'a self, row: &'a BindingRow) -> BoxFut<'a, bool> {
            Box::pin(async move { row.id == LIVE.to_string() })
        }

        fn sender_belongs_to_seat<'a>(
            &'a self,
            _event: &'a HookEvent,
            _row: &'a BindingRow,
        ) -> BoxFut<'a, bool> {
            Box::pin(async { false })
        }
    }

    impl ManagedRunOwner for GateChecks {
        fn read_run<'a>(
            &'a self,
            _run_id: &'a str,
        ) -> BoxFut<'a, Result<Option<ManagedRunState>, DispatchError>> {
            panic!("a stale managed delivery cannot read a run")
        }

        fn finalize_resume<'a>(
            &'a self,
            _original_run_id: &'a str,
            _successor_run_id: &'a str,
            _child_session_id: &'a str,
        ) -> BoxFut<'a, Result<(), FinalizationFailure>> {
            panic!("this fixture does not finalize runs")
        }
    }

    pub(super) fn database() -> anyhow::Result<RunDatabase> {
        let url = database_url_for_tests()?;
        let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
        anyhow::ensure!(
            guard.mode == GuardMode::TestHub,
            "use the isolated test hub"
        );
        let identity = schema_identity();
        Ok(start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )?)
    }

    pub(super) async fn seed(pool: &Pool) -> anyhow::Result<()> {
        let user = Uuid::from_u128(101);
        let client = pool.get().await?;
        client
            .execute(
                "INSERT INTO users (id, email, name, password_hash)
                 VALUES ($1, 'preparation@example.invalid', 'Fixture', 'unused')",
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
                "INSERT INTO projects (id, name) VALUES ($1, 'preparation-fixture')",
                &[&PROJECT],
            )
            .await?;
        for id in [LIVE, STALE, STOP, END] {
            client
                .execute(
                    "INSERT INTO sessions
                         (id, external_id, machine_id, source, project_id, status, terminal_context)
                     VALUES ($1, $2, $3, 'claude', $4, 'expired', $5)",
                    &[
                        &id,
                        &id.to_string(),
                        &MACHINE,
                        &PROJECT,
                        &json!({"cwd": "/fixture/old"}),
                    ],
                )
                .await?;
        }
        client
            .execute(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, status, prompt)
                 VALUES ($1, $2, $3, 'claude', 'running', 'fixture')",
                &[&MANAGED_RUN, &MACHINE, &LIVE],
            )
            .await?;
        client
            .execute(
                "UPDATE sessions SET agent_run_id = $1 WHERE id = $2",
                &[&MANAGED_RUN, &STALE],
            )
            .await?;
        Ok(())
    }

    pub(super) fn event(id: Uuid, kind: HookEventType) -> HookEvent {
        let mut context = json!({"cwd": "/fixture/new"});
        if id == STALE {
            context["gobby_agent_run_id"] = json!(Uuid::from_u128(109).to_string());
        }
        HookEvent {
            event_type: kind,
            session_id: id.to_string(),
            source: SessionSource::Claude,
            timestamp: OffsetDateTime::UNIX_EPOCH,
            data: [("terminal_context".into(), context)].into_iter().collect(),
            machine_id: Some(MACHINE.to_string()),
            cwd: Some("/fixture/new".into()),
            user_id: None,
            project_id: Some(PROJECT.to_string()),
            task_id: None,
            workflow_id: None,
            metadata: [("_platform_session_id".into(), json!(id))]
                .into_iter()
                .collect(),
            lifecycle: Default::default(),
        }
    }

    struct Observation {
        result: Result<Option<HookResponse>, DispatchError>,
        session: SessionRow,
        delegated: Vec<PreparationEffect>,
        event: HookEvent,
    }

    async fn prepare(pool: &Pool, id: Uuid, kind: HookEventType) -> anyhow::Result<Observation> {
        prepare_event(pool, id, event(id, kind)).await
    }

    async fn prepare_event(pool: &Pool, id: Uuid, event: HookEvent) -> anyhow::Result<Observation> {
        observe_preparation(pool, id, event, None).await
    }

    async fn observe_preparation(
        pool: &Pool,
        id: Uuid,
        mut event: HookEvent,
        processor: Option<&Processor>,
    ) -> anyhow::Result<Observation> {
        let status: StatusSink = Arc::new(|_| {});
        let rows = HookRows::new(pool, &status, None, MACHINE);
        let coordinator = SessionCoordinator::default();
        let sessions = HookPreparationOwner::new(
            pool,
            &rows,
            &coordinator,
            MACHINE,
            PassProject::Project(PROJECT),
        );
        let remaining = RemainingEffects {
            allow: processor.is_some(),
            ..Default::default()
        };
        let mut owner = ComposedPreparationOwner::new(sessions, &remaining);
        if let Some(processor) = processor {
            owner = owner.with_processor(processor);
        }
        let machine = MACHINE.to_string();
        let preparation = CoordinatedPreparation {
            coordinator: &coordinator,
            hub_machine: &machine,
            owner: &owner,
            terminal: &GateChecks,
            managed: &GateChecks,
            refs: None,
        };
        let mut result = preparation
            .prepare(
                &mut event,
                EpochScope::Local,
                None,
                Instant::now() + Duration::from_secs(5),
                &mut None,
            )
            .await;
        if processor.is_some() && matches!(result, Ok(None)) {
            result = preparation
                .post_activation(&mut event, EpochScope::Local, &mut None)
                .await;
        }
        let session = rows.get(id).await?.expect("fixture session exists");
        assert_eq!(event.metadata["_platform_session_id"], json!(id));
        let delegated = remaining.calls.into_inner().unwrap();
        Ok(Observation {
            result,
            session,
            delegated,
            event,
        })
    }

    struct ProcessorFixture {
        root: PathBuf,
        machine: Uuid,
        sessions: Vec<Uuid>,
    }

    impl ProcessorHost for ProcessorFixture {
        fn ledger(&self) -> Option<LiveLedger<'_>> {
            None
        }

        fn wall_clock(&self) -> DateTime<Utc> {
            DateTime::UNIX_EPOCH
        }

        fn reads_quota(&self, _: &str, _: &QuotaSignal) -> bool {
            false
        }

        fn turn_generation(&self, _: Uuid) -> BoxFut<'_, Result<i64, DomainError>> {
            Box::pin(async { Ok(0) })
        }

        fn observe_quota<'a>(
            &'a self,
            _: &'a str,
            _: String,
            _: Vec<QuotaSignal>,
        ) -> BoxFut<'a, Result<(), DomainError>> {
            Box::pin(async { Ok(()) })
        }

        fn local_machine(&self) -> Uuid {
            self.machine
        }

        fn transcript_roots(&self) -> Vec<PathBuf> {
            vec![self.root.clone()]
        }

        fn session(&self, id: Uuid) -> BoxFut<'_, Result<Option<ProcessorSession>, DomainError>> {
            Box::pin(async move {
                Ok(self.sessions.contains(&id).then(|| ProcessorSession {
                    machine_id: self.machine,
                    source: "claude".into(),
                    transcript_path: Some(self.root.join(format!("{id}.jsonl"))),
                }))
            })
        }

        fn observe(&self, _: ProcessorEvent) -> BoxFut<'_, Result<(), DomainError>> {
            Box::pin(async { Ok(()) })
        }

        fn now(&self) -> Duration {
            Duration::ZERO
        }

        fn sleep(&self, delay: Duration) -> BoxFut<'_, ()> {
            Box::pin(tokio::time::sleep(delay))
        }
    }

    pub(crate) fn test_processor(root: PathBuf, machine: Uuid, sessions: Vec<Uuid>) -> Processor {
        let cache = root.join("cache");
        Processor::new(
            Arc::new(ProcessorFixture {
                root,
                machine,
                sessions,
            }),
            cache,
        )
    }

    #[test]
    fn dormant_preparation_binds_processor_to_verified_transcript() -> anyhow::Result<()> {
        let database = database()?;
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let associated = root.join(format!("{STOP}.jsonl"));
        let reported = root.join("unverified.jsonl");
        let live_path = root.join(format!("{LIVE}.jsonl"));
        std::fs::write(&associated, b"{}\n")?;

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let pool = Pool::build(
                    database.url(),
                    PoolSettings {
                        max_size: 2,
                        application_name: "gobby-gdaemon-processor-lifecycle-test".into(),
                        acquire_timeout: Duration::from_secs(5),
                    },
                )?;
                seed(&pool).await?;
                pool.get()
                    .await?
                    .execute(
                        "UPDATE sessions SET transcript_path = $1 WHERE id = $2",
                        &[&associated.to_str().expect("UTF-8 fixture path"), &STOP],
                    )
                    .await?;

                let processor = test_processor(root, MACHINE, vec![STOP, LIVE]);
                processor.register(LIVE, &live_path, "claude").await?;
                assert!(processor.state(LIVE).is_some());

                let mut tool = event(STOP, HookEventType::BeforeTool);
                tool.data.insert("transcript_path".into(), json!(reported));
                let checked = observe_preparation(&pool, STOP, tool, Some(&processor)).await?;
                assert!(matches!(checked.result, Ok(None)), "{:?}", checked.result);
                let blocked = observe_preparation(
                    &pool,
                    LIVE,
                    event(LIVE, HookEventType::SessionEnd),
                    Some(&processor),
                )
                .await?;
                assert!(matches!(blocked.result, Ok(Some(_))));
                assert!(processor.state(LIVE).is_some());

                let registration = processor
                    .state(STOP)
                    .map(|state| (state.transcript_path, state.source));
                assert_eq!(registration, Some((associated, "claude".to_owned())));
                Ok(())
            })
    }

    #[test]
    fn dormant_preparation_routes_scoped_effects_after_terminal_and_managed_gates()
    -> anyhow::Result<()> {
        use PreparationEffect::SettleReceipts;

        let database = database()?;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let pool = Pool::build(
                    database.url(),
                    PoolSettings {
                        max_size: 2,
                        application_name: "gobby-gdaemon-dormant-preparation-test".into(),
                        acquire_timeout: Duration::from_secs(5),
                    },
                )?;
                seed(&pool).await?;

                let live = prepare(&pool, LIVE, HookEventType::SessionEnd).await?;
                let stale = prepare(&pool, STALE, HookEventType::Stop).await?;
                for blocked in [live, stale] {
                    assert!(matches!(blocked.result, Ok(Some(_))));
                    assert!(blocked.delegated.is_empty());
                    assert_eq!(blocked.session.status.as_deref(), Some("expired"));
                    assert_eq!(
                        blocked.session.terminal_context,
                        Some(json!({"cwd": "/fixture/old"}))
                    );
                }

                let stopped = prepare(&pool, STOP, HookEventType::Stop).await?;
                let ended = prepare(&pool, END, HookEventType::SessionEnd).await?;
                let observations = [stopped, ended].map(|admitted| {
                    (
                        admitted.result.err(),
                        admitted.delegated,
                        admitted.session.status,
                        admitted.session.terminal_context,
                    )
                });
                assert_eq!(
                    observations,
                    ["active", "expired"].map(|status| (
                        Some(DispatchError::CallerScopeRefused),
                        vec![SettleReceipts],
                        Some(status.to_owned()),
                        Some(json!({"cwd": "/fixture/new"})),
                    ))
                );
                Ok(())
            })
    }

    #[test]
    fn dormant_preparation_repairs_the_recovered_codex_seat_after_revival() -> anyhow::Result<()> {
        let database = database()?;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let pool = Pool::build(
                    database.url(),
                    PoolSettings {
                        max_size: 2,
                        application_name: "gobby-gdaemon-codex-seat-test".into(),
                        acquire_timeout: Duration::from_secs(5),
                    },
                )?;
                seed(&pool).await?;
                let remote_machine = Uuid::from_u128(110);
                let remote_session = Uuid::from_u128(111);
                let client = pool.get().await?;
                client
                    .execute(
                        "UPDATE sessions SET source = 'codex' WHERE id IN ($1, $2)",
                        &[&STOP, &END],
                    )
                    .await?;
                client
                    .execute(
                        "INSERT INTO machines (id, owner_user_id)
                         SELECT $1, owner_user_id FROM machines WHERE id = $2",
                        &[&remote_machine, &MACHINE],
                    )
                    .await?;
                client
                    .execute(
                        "INSERT INTO sessions
                         (id, external_id, machine_id, source, project_id, status, session_type)
                         VALUES ($1, $2, $3, 'codex', $4, 'active', 'terminal')",
                        &[
                            &remote_session,
                            &remote_session.to_string(),
                            &remote_machine,
                            &PROJECT,
                        ],
                    )
                    .await?;
                drop(client);

                let status: StatusSink = Arc::new(|_| {});
                let rows = HookRows::new(&pool, &status, None, MACHINE);
                let coordinator = SessionCoordinator::default();
                let sessions = HookPreparationOwner::new(
                    &pool,
                    &rows,
                    &coordinator,
                    MACHINE,
                    PassProject::Project(PROJECT),
                );
                let remaining = RemainingEffects {
                    allow: true,
                    ..Default::default()
                };
                let repair = RecordedTerminalRepair::default();
                let owner = ComposedPreparationOwner::new(sessions, &remaining)
                    .with_automatic_terminal_repair(&repair);
                let machine = MACHINE.to_string();
                let preparation = CoordinatedPreparation {
                    coordinator: &coordinator,
                    hub_machine: &machine,
                    owner: &owner,
                    terminal: &GateChecks,
                    managed: &GateChecks,
                    refs: None,
                };

                for (id, kind, scope) in [
                    (
                        remote_session,
                        HookEventType::Stop,
                        EpochScope::Remote(remote_machine),
                    ),
                    (END, HookEventType::SessionEnd, EpochScope::Local),
                    (LIVE, HookEventType::Stop, EpochScope::Local),
                ] {
                    let mut control = event(id, kind);
                    control.source = SessionSource::Codex;
                    control.machine_id = Some(scope.machine().unwrap_or(MACHINE).to_string());
                    control.metadata.remove("_platform_session_id");
                    assert!(
                        preparation
                            .prepare(
                                &mut control,
                                scope,
                                None,
                                Instant::now() + Duration::from_secs(5),
                                &mut None
                            )
                            .await?
                            .is_none()
                    );
                    assert_eq!(control.metadata["_platform_session_id"], json!(id));
                    assert!(repair.0.lock().unwrap().is_empty());
                }

                let mut recovered = event(STOP, HookEventType::Stop);
                recovered.metadata.remove("_platform_session_id");
                assert!(
                    preparation
                        .prepare(
                            &mut recovered,
                            EpochScope::Local,
                            None,
                            Instant::now() + Duration::from_secs(5),
                            &mut None
                        )
                        .await?
                        .is_none()
                );
                assert_eq!(recovered.metadata["_platform_session_id"], json!(STOP));
                let calls = repair.0.into_inner().unwrap();
                assert_eq!(
                    calls.len(),
                    1,
                    "repair must receive the recovered Codex row"
                );
                let repaired = &calls[0];
                assert_eq!(repaired.id, STOP);
                assert_eq!(repaired.machine_id, MACHINE);
                assert_eq!(repaired.project_id, PROJECT);
                assert_eq!(repaired.source, "codex");
                assert_eq!(repaired.status.as_deref(), Some("active"));
                assert_eq!(
                    repaired.terminal_context,
                    Some(json!({"cwd": "/fixture/new"}))
                );
                Ok(())
            })
    }

    #[test]
    fn dormant_preparation_enriches_task_context_from_worked_on() -> anyhow::Result<()> {
        let database = database()?;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let pool = Pool::build(
                    database.url(),
                    PoolSettings {
                        max_size: 2,
                        application_name: "gobby-gdaemon-task-context-test".into(),
                        acquire_timeout: Duration::from_secs(5),
                    },
                )?;
                seed(&pool).await?;
                let older = Uuid::new_v4();
                let newest = Uuid::new_v4();
                let unlinked = Uuid::new_v4();
                let foreign_task = Uuid::new_v4();
                let foreign_project = Uuid::new_v4();
                {
                    let client = pool.get().await?;
                    client
                        .execute(
                            "INSERT INTO projects (id, name) VALUES ($1, 'other-task-context-fixture')",
                            &[&foreign_project],
                        )
                        .await?;
                    for (id, project, title, seq_num) in [
                        (older, PROJECT, "Earlier work", 1_i32),
                        (newest, PROJECT, "Current work", 2_i32),
                        (unlinked, PROJECT, "Other session work", 3_i32),
                        (foreign_task, foreign_project, "Outside project work", 1_i32),
                    ] {
                        client
                            .execute(
                                "INSERT INTO tasks (id, project_id, title, seq_num, created_at, updated_at)
                                 VALUES ($1, $2, $3, $4::int, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
                                &[&id, &project, &title, &seq_num],
                            )
                            .await?;
                    }
                    for (session, task, action, linked_at) in [
                        (LIVE, older, "worked_on", "2026-01-01T00:00:00Z"),
                        (LIVE, newest, "worked_on", "2026-01-02T00:00:00Z"),
                        (LIVE, unlinked, "discovered", "2026-01-03T00:00:00Z"),
                        (STOP, unlinked, "worked_on", "2026-01-04T00:00:00Z"),
                        (LIVE, foreign_task, "worked_on", "2026-01-05T00:00:00Z"),
                    ] {
                        client
                            .execute(
                                "INSERT INTO session_tasks (session_id, task_id, action, created_at)
                                 VALUES ($1, $2, $3, $4::text::timestamptz)",
                                &[&session, &task, &action, &linked_at],
                            )
                            .await?;
                    }
                }

                let inferred = prepare(&pool, LIVE, HookEventType::SessionEnd).await?;
                assert!(matches!(inferred.result, Ok(Some(_))));
                assert_eq!(inferred.event.task_id, Some(newest.to_string()));
                assert_eq!(inferred.event.metadata["_task_id_origin"], "session_context");
                assert_eq!(
                    inferred.event.metadata["_task_context"],
                    json!({"id": newest, "title": "Current work", "state": "ready"})
                );
                assert_eq!(inferred.event.metadata["_task_title"], "Current work");

                let mut event_with_task = event(LIVE, HookEventType::SessionEnd);
                event_with_task.task_id = Some(older.to_string());
                let explicit = prepare_event(&pool, LIVE, event_with_task).await?;
                assert!(matches!(explicit.result, Ok(Some(_))));
                assert_eq!(explicit.event.task_id, Some(older.to_string()));
                assert_eq!(explicit.event.metadata["_task_id_origin"], "explicit");
                assert_eq!(
                    explicit.event.metadata["_task_context"],
                    json!({"id": older, "title": "Earlier work", "state": "ready"})
                );
                assert_eq!(explicit.event.metadata["_task_title"], "Earlier work");

                let mut event_with_task = event(LIVE, HookEventType::SessionEnd);
                event_with_task.task_id = Some(unlinked.to_string());
                let miss = prepare_event(&pool, LIVE, event_with_task).await?;
                assert!(matches!(miss.result, Ok(Some(_))));
                assert_eq!(miss.event.task_id, Some(unlinked.to_string()));
                assert_eq!(miss.event.metadata["_task_id_origin"], "explicit");
                assert!(!miss.event.metadata.contains_key("_task_context"));
                assert!(!miss.event.metadata.contains_key("_task_title"));

                let mut event_with_task = event(LIVE, HookEventType::SessionEnd);
                event_with_task.task_id = Some(foreign_task.to_string());
                let foreign = prepare_event(&pool, LIVE, event_with_task).await?;
                assert!(matches!(foreign.result, Ok(Some(_))));
                assert_eq!(foreign.event.metadata["_task_id_origin"], "explicit");
                assert!(!foreign.event.metadata.contains_key("_task_context"));

                let no_link = prepare(&pool, STALE, HookEventType::Stop).await?;
                assert!(matches!(no_link.result, Ok(Some(_))));
                assert_eq!(no_link.event.task_id, None);
                assert!(!no_link.event.metadata.contains_key("_task_id_origin"));
                assert!(!no_link.event.metadata.contains_key("_task_context"));
                assert!(!no_link.event.metadata.contains_key("_task_title"));
                Ok(())
            })
    }
}
