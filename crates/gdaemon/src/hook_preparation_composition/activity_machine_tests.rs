use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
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
use serde_json::{Value, json};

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
    post_activation_in_scope(pool, sink, pulse, hook, EpochScope::Local).await
}

async fn post_activation_in_scope(
    pool: &Pool,
    sink: &StatusSink,
    pulse: &ActivityPulse,
    hook: &mut HookEvent,
    scope: EpochScope,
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
    let owner = ComposedPreparationOwner::new(sessions, &remaining)
        .with_activity_pulse(pulse)
        .with_machine_ingress();
    let machine = MACHINE.to_string();
    let preparation = CoordinatedPreparation {
        coordinator: &coordinator,
        hub_machine: &machine,
        owner: &owner,
        terminal: &GateChecks,
        managed: &GateChecks,
        refs: None,
    };
    let verdict = preparation.post_activation(hook, scope, &mut None).await?;
    assert!(verdict.is_none(), "fixture hook was blocked: {verdict:?}");
    Ok(())
}

#[test]
fn machine_ingress_refreshes_only_the_admitted_existing_machine() -> anyhow::Result<()> {
    let database = database()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = pool(database.url())?;
            seed(&pool).await?;
            make_active(&pool, STOP).await?;
            let admitted = Uuid::from_u128(202);
            let old = DateTime::UNIX_EPOCH;
            let (owner, foreign) = pool
                .transaction(None, async |tx| -> anyhow::Result<(Uuid, Value)> {
                    let row = tx
                        .query_one(
                            "SELECT owner_user_id, to_jsonb(m) FROM machines m WHERE id = $1",
                            &[&MACHINE],
                        )
                        .await?;
                    let owner: Uuid = row.try_get(0)?;
                    tx.execute(
                        "INSERT INTO machines (id, owner_user_id, last_seen, hostname, os, label, tailscale_name)
                         VALUES ($1, $2, $3, 'old-host', 'old-os', 'kept-label', 'kept-tail')",
                        &[&admitted, &owner, &old],
                    )
                    .await?;
                    Ok((owner, row.try_get(1)?))
                })
                .await?;
            let pulse = ActivityPulse::default();
            let sink = status_sink(&pulse_context(&pulse));
            let mut hook = event(STOP, HookEventType::Notification);
            hook.data.insert("machineId".into(), json!(MACHINE));
            hook.data.insert("host_name".into(), json!("  new-host  "));
            hook.data.insert("platform".into(), json!("new-os"));
            hook.data.insert("machineLabel".into(), json!("   "));
            post_activation_in_scope(&pool, &sink, &pulse, &mut hook, EpochScope::Remote(admitted))
                .await?;

            assert!(!hook.metadata.contains_key("_platform_session_id"));
            let client = pool.get().await?;
            let foreign_after = client
                .query_one("SELECT to_jsonb(m) FROM machines m WHERE id = $1", &[&MACHINE])
                .await?
                .try_get::<_, Value>(0)?;
            assert_eq!(foreign_after, foreign, "a foreign session cannot refresh its machine");
            let current = client
                .query_one(
                    "SELECT last_seen, hostname, os, label, tailscale_name, owner_user_id
                     FROM machines WHERE id = $1",
                    &[&admitted],
                )
                .await?;
            let first_seen: DateTime<Utc> = current.try_get(0)?;
            assert!(first_seen > old, "admitted ingress must refresh an existing machine");
            assert_eq!(current.try_get::<_, &str>(1)?, "new-host");
            assert_eq!(current.try_get::<_, &str>(2)?, "new-os");
            assert_eq!(current.try_get::<_, &str>(3)?, "kept-label");
            assert_eq!(current.try_get::<_, &str>(4)?, "kept-tail");
            assert_eq!(current.try_get::<_, Uuid>(5)?, owner);
            drop(client);

            hook.data.insert("tailscaleName".into(), json!("new-tail"));
            post_activation_in_scope(&pool, &sink, &pulse, &mut hook, EpochScope::Remote(admitted))
                .await?;
            let again = pool.get().await?
                .query_one("SELECT last_seen, tailscale_name FROM machines WHERE id = $1", &[&admitted])
                .await?;
            assert_eq!(again.try_get::<_, DateTime<Utc>>(0)?, first_seen);
            assert_eq!(again.try_get::<_, &str>(1)?, "new-tail");
            Ok(())
        })
}

#[test]
fn machine_ingress_leaves_an_unknown_machine_unregistered() -> anyhow::Result<()> {
    let database = database()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = pool(database.url())?;
            seed(&pool).await?;
            let unknown = Uuid::from_u128(202);
            let pulse = ActivityPulse::default();
            let sink = status_sink(&pulse_context(&pulse));
            let mut hook = event(Uuid::from_u128(203), HookEventType::Notification);
            hook.metadata.remove("_platform_session_id");
            hook.data.insert("hostname".into(), json!("unknown-host"));
            post_activation_in_scope(&pool, &sink, &pulse, &mut hook, EpochScope::Remote(unknown))
                .await?;
            let client = pool.get().await?;
            let count: i64 = client
                .query_one("SELECT count(*) FROM machines", &[])
                .await?
                .try_get(0)?;
            assert_eq!(count, 1, "ingress must never register a machine");
            Ok(())
        })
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
