//! Dormant owner composition for admitted hook session preparation.

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_ingress::{
    pipeline::DispatchError,
    sessions::{
        coordinator::{StartupKey, StartupMark, StartupRegistration},
        lookup::{BindingRow, BoundSession},
        preparation::{PreparationEffect, PreparationOwner, SelectedSession, Selection},
    },
};
use gobby_workflows::{
    engine::tool_class::ToolClassPolicy,
    event::{HookEvent, HookResponse},
};

use crate::hook_preparation::HookPreparationOwner;

/// Combines the scoped Sessions owner with the caller's remaining preparation effects.
pub struct ComposedPreparationOwner<'a> {
    sessions: HookPreparationOwner<'a>,
    remaining: &'a dyn PreparationOwner,
}

impl<'a> ComposedPreparationOwner<'a> {
    pub fn new(sessions: HookPreparationOwner<'a>, remaining: &'a dyn PreparationOwner) -> Self {
        Self {
            sessions,
            remaining,
        }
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
        match effect {
            PreparationEffect::BackfillTerminal | PreparationEffect::ReviveExpired => {
                self.sessions.effect(event, scope, session, effect)
            }
            _ => self.remaining.effect(event, scope, session, effect),
        }
    }

    fn reconcile<'a>(&'a self, event: &'a mut HookEvent) -> BoxFut<'a, Result<(), DispatchError>> {
        self.remaining.reconcile(event)
    }

    fn tool_classes<'a>(
        &'a self,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<ToolClassPolicy, DispatchError>> {
        self.remaining.tool_classes(event)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };

    use gobby_core::{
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
    use gobby_sessions::{hook_rows::HookRows, model::SessionRow, mutate::StatusSink};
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

    const MACHINE: Uuid = Uuid::from_u128(102);
    const PROJECT: Uuid = Uuid::from_u128(103);
    const MANAGED_RUN: Uuid = Uuid::from_u128(104);
    const LIVE: Uuid = Uuid::from_u128(105);
    const STALE: Uuid = Uuid::from_u128(106);
    const STOP: Uuid = Uuid::from_u128(107);
    const END: Uuid = Uuid::from_u128(108);

    #[derive(Default)]
    struct RemainingEffects(Mutex<Vec<PreparationEffect>>);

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
            self.0.lock().unwrap().push(effect);
            Box::pin(async move {
                match effect {
                    PreparationEffect::EnrichTaskContext => Ok(None),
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

    struct GateChecks;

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

    fn database() -> anyhow::Result<RunDatabase> {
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

    async fn seed(pool: &Pool) -> anyhow::Result<()> {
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

    fn event(id: Uuid, kind: HookEventType) -> HookEvent {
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
    }

    async fn prepare(pool: &Pool, id: Uuid, kind: HookEventType) -> anyhow::Result<Observation> {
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
        let remaining = RemainingEffects::default();
        let owner = ComposedPreparationOwner::new(sessions, &remaining);
        let machine = MACHINE.to_string();
        let preparation = CoordinatedPreparation {
            coordinator: &coordinator,
            hub_machine: &machine,
            owner: &owner,
            terminal: &GateChecks,
            managed: &GateChecks,
            refs: None,
        };
        let mut event = event(id, kind);
        let result = preparation
            .prepare(
                &mut event,
                EpochScope::Local,
                Instant::now() + Duration::from_secs(5),
            )
            .await;
        let session = rows.get(id).await?.expect("fixture session exists");
        assert_eq!(event.metadata["_platform_session_id"], json!(id));
        let delegated = remaining.0.into_inner().unwrap();
        Ok(Observation {
            result,
            session,
            delegated,
        })
    }

    #[test]
    fn dormant_preparation_routes_scoped_effects_after_terminal_and_managed_gates()
    -> anyhow::Result<()> {
        use PreparationEffect::{EnrichTaskContext, SettleReceipts};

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
                    assert_eq!(blocked.delegated, [EnrichTaskContext]);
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
                        vec![EnrichTaskContext, SettleReceipts],
                        Some(status.to_owned()),
                        Some(json!({"cwd": "/fixture/new"})),
                    ))
                );
                Ok(())
            })
    }
}
