use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_ingress::pipeline::ordering::SessionPreparation;
use gobby_ingress::sessions::{
    coordinator::SessionCoordinator, preparation::CoordinatedPreparation,
};
use gobby_sessions::activity_pulse::ActivityPulse;
use gobby_sessions::end_status::{EndDisposition, EndStatusOutcome, end_session_status_in};
use gobby_sessions::hook_rows::{HookMutationScope, HookRows};
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::status_sink;
use gobby_workflows::engine::driver::PassProject;

use super::tests::{
    GateChecks, LIVE, MACHINE, PROJECT, RemainingEffects, STOP, database, event, seed,
};
use super::*;
use crate::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};

fn pool(url: &str) -> anyhow::Result<Pool> {
    Ok(Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-activity-pulse-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?)
}

fn pulse_context(pulse: &ActivityPulse) -> FamilyContext {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let mut extensions = Extensions::new();
    extensions.insert(pulse.clone());
    FamilyContext::new(ContextParts {
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: None,
        config,
        home: Default::default(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    })
}

async fn post_activation(
    pool: &Pool,
    sink: &StatusSink,
    pulse: &ActivityPulse,
    hook: &mut HookEvent,
) -> anyhow::Result<()> {
    let rows = HookRows::new(pool, sink, None, MACHINE);
    let coordinator = SessionCoordinator::default();
    let sessions = HookPreparationOwner::new(
        pool,
        &rows,
        &coordinator,
        MACHINE,
        PassProject::Project(PROJECT),
    );
    let mut remaining = RemainingEffects::default();
    remaining.allow = true;
    let owner = ComposedPreparationOwner::new(sessions, &remaining).with_activity_pulse(pulse);
    let machine = MACHINE.to_string();
    let preparation = CoordinatedPreparation {
        coordinator: &coordinator,
        hub_machine: &machine,
        owner: &owner,
        terminal: &GateChecks,
        managed: &GateChecks,
        refs: None,
    };
    let verdict = preparation.post_activation(hook, EpochScope::Local).await?;
    assert!(verdict.is_none(), "fixture hook was blocked: {verdict:?}");
    Ok(())
}

async fn make_active(pool: &Pool, id: Uuid) -> anyhow::Result<()> {
    pool.transaction(None, async |tx| -> anyhow::Result<()> {
        tx.execute(
            "UPDATE sessions SET status = 'active' WHERE id = $1",
            &[&id],
        )
        .await?;
        Ok(())
    })
    .await
}

#[test]
fn activity_pulse_records_only_the_admitted_binding() -> anyhow::Result<()> {
    let database = database()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = pool(database.url())?;
            seed(&pool).await?;
            make_active(&pool, STOP).await?;
            let foreign_machine = Uuid::new_v4();
            pool.transaction(None, async |tx| -> anyhow::Result<()> {
                tx.execute(
                    "INSERT INTO machines (id, owner_user_id)
                     SELECT $1, owner_user_id FROM machines WHERE id = $2",
                    &[&foreign_machine, &MACHINE],
                )
                .await?;
                tx.execute(
                    "UPDATE sessions SET machine_id = $2, status = 'active' WHERE id = $1",
                    &[&LIVE, &foreign_machine],
                )
                .await?;
                Ok(())
            })
            .await?;
            let pulse = ActivityPulse::default();
            let context = pulse_context(&pulse);
            let sink = status_sink(&context);
            let unknown = Uuid::new_v4();
            let mut unbound = event(unknown, HookEventType::Notification);
            post_activation(&pool, &sink, &pulse, &mut unbound).await?;
            assert_eq!(pulse.last(&unknown.to_string()), None);

            let mut foreign = event(LIVE, HookEventType::Notification);
            post_activation(&pool, &sink, &pulse, &mut foreign).await?;
            let mut bound = event(STOP, HookEventType::Notification);
            post_activation(&pool, &sink, &pulse, &mut bound).await?;
            assert_eq!(pulse.last(&LIVE.to_string()), None);
            assert!(
                pulse.last(&STOP.to_string()).is_some(),
                "an admitted bound notification must record a pulse"
            );
            Ok(())
        })
}

async fn end(
    pool: &Pool,
    id: Uuid,
    disposition: EndDisposition,
    sink: StatusSink,
) -> anyhow::Result<EndStatusOutcome> {
    let scope = HookMutationScope {
        machine_id: MACHINE,
        project_id: PROJECT,
    };
    pool.transaction(None, async |tx| -> anyhow::Result<_> {
        Ok(end_session_status_in(tx, id, scope, disposition, sink).await?)
    })
    .await
}

#[test]
fn activity_pulse_clears_committed_end_and_stays_cleared_on_replay() -> anyhow::Result<()> {
    let database = database()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = pool(database.url())?;
            seed(&pool).await?;
            make_active(&pool, STOP).await?;
            make_active(&pool, LIVE).await?;
            let pulse = ActivityPulse::default();
            let context = pulse_context(&pulse);
            let sink = status_sink(&context);
            let reader = context
                .extension::<ActivityPulse>()
                .expect("shared pulse handle");
            let stopped = STOP.to_string();
            let resuming = LIVE.to_string();
            let now = Utc::now();
            pulse.record(&stopped, now);
            pulse.record(&resuming, now);
            let delivery = event(STOP, HookEventType::SessionEnd);
            post_activation(&pool, &sink, &pulse, &mut delivery.clone()).await?;
            assert!(
                matches!(
                    end(&pool, STOP, EndDisposition::Ordinary, sink.clone()).await?,
                    EndStatusOutcome::Applied(_)
                ),
                "ordinary end must commit the terminal transition"
            );
            assert!(
                matches!(
                    end(&pool, LIVE, EndDisposition::Compact, sink.clone()).await?,
                    EndStatusOutcome::Applied(_)
                ),
                "compact must commit the resumable transition"
            );
            assert_eq!(reader.last(&resuming), Some(now));
            assert_eq!(
                reader.last(&stopped),
                None,
                "committed end must clear the pulse"
            );

            let mut replay = delivery;
            post_activation(&pool, &sink, &pulse, &mut replay).await?;
            assert!(matches!(
                end(&pool, STOP, EndDisposition::Ordinary, sink).await?,
                EndStatusOutcome::AlreadyTerminal
            ));
            assert_eq!(
                reader.last(&stopped),
                None,
                "terminal replay cannot recreate a pulse"
            );
            Ok(())
        })
}
