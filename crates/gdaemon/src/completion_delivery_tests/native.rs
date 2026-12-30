use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use gobby_agents::completion_wait::CompletionWaiter;
use gobby_agents::messaging::{Mailbox, Message, WakeDispatcher, WakeOutcome};
use gobby_agents::runs::completion::{CompletionHandoff, ExitFacts, compose_exit};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::family::{Extensions, FamilyContext, lifecycle::SpawnKind};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::recovery_step::{
    BarrierOutcome, RecoveryRegistry, RecoverySlot, StepInput, StepOutput, StepTiming,
};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use tokio::time::Instant;
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

use super::{RUN, subscribers_database};
use crate::completion_delivery::native::{NativeDelivery, NativePort, install};

#[path = "remote_run.rs"]
mod remote_run;
#[path = "shared_waiter.rs"]
mod shared_waiter;
#[path = "wake_intent.rs"]
mod wake_intent;

const DEPLOYMENT: &str = "native-completion-test";
const MACHINE: Uuid = Uuid::from_u128(0x5201);
const FOREIGN: Uuid = Uuid::from_u128(0x5202);
const PROJECT: Uuid = Uuid::from_u128(0x5203);
const FIRST: Uuid = Uuid::from_u128(0x5204);
const SECOND: Uuid = Uuid::from_u128(0x5205);

struct Wakes {
    delivered: Mutex<Vec<(Uuid, Uuid)>>,
    fail_next: AtomicBool,
    defer_next: AtomicBool,
    pool: Arc<Pool>,
}

pub(crate) async fn recover_session_end_completion(pool: &Arc<Pool>, machine: Uuid) -> Result<()> {
    let wakes = Arc::new(Wakes {
        delivered: Mutex::default(),
        fail_next: AtomicBool::default(),
        defer_next: AtomicBool::default(),
        pool: Arc::clone(pool),
    });
    let mailbox = Arc::new(Mailbox::new(Arc::clone(pool), wakes));
    NativeDelivery::new(Arc::clone(pool), mailbox, machine, Arc::default())
        .recover()
        .await?;
    Ok(())
}

impl Wakes {
    fn sessions(&self) -> Vec<Uuid> {
        let mut sessions: Vec<_> = self
            .delivered
            .lock()
            .unwrap()
            .iter()
            .map(|(_, session)| *session)
            .collect();
        sessions.sort_unstable();
        sessions
    }
}

impl WakeDispatcher for Wakes {
    fn dispatch<'a>(
        &'a self,
        messages: &'a [Message],
    ) -> BoxFut<'a, Result<Vec<WakeOutcome>, DomainError>> {
        Box::pin(async move {
            if self.fail_next.swap(false, Ordering::AcqRel) {
                return Err(DomainError::new(
                    DomainErrorClass::Unavailable,
                    "fixture dispatcher unavailable",
                ));
            }
            if self.defer_next.swap(false, Ordering::AcqRel) {
                return Ok(messages
                    .iter()
                    .map(|message| WakeOutcome {
                        message_id: message.id,
                        session_id: message.to_session,
                        delivered: false,
                        details: json!({"decline_reason": "session_active"}),
                    })
                    .collect());
            }
            let mut outcomes = Vec::with_capacity(messages.len());
            for message in messages {
                // Stand in for the shared replay adapter's durable receipt while
                // recording which notices would reach the host.
                let delivered = self
                    .pool
                    .fenced_transaction(None, async |tx| -> Result<bool, TransactionError> {
                        let session = message.to_session;
                        tx.query_one("SELECT id FROM sessions WHERE id = $1 FOR UPDATE", &[&session])
                            .await?;
                        let row = tx
                            .query_opt(
                                "SELECT (variables->>'live_wake_sent_at')::timestamptz >= $2
                                 FROM session_variables WHERE session_id = $1",
                                &[&session, &message.sent_at],
                            )
                            .await?;
                        if row.and_then(|row| row.get(0)) == Some(true) {
                            return Ok(false);
                        }
                        tx.execute(
                            "INSERT INTO session_variables (session_id, variables)
                             VALUES ($1, jsonb_build_object('live_wake_sent_at', statement_timestamp()))
                             ON CONFLICT (session_id) DO UPDATE
                             SET variables = session_variables.variables || EXCLUDED.variables",
                            &[&session],
                        )
                        .await?;
                        Ok(true)
                    })
                    .await
                    .map_err(DomainError::internal)?;
                if delivered {
                    self.delivered
                        .lock()
                        .unwrap()
                        .push((message.id, message.to_session));
                }
                outcomes.push(WakeOutcome {
                    message_id: message.id,
                    session_id: message.to_session,
                    delivered,
                    details: json!({}),
                });
            }
            Ok(outcomes)
        })
    }
}

type Notice = (Uuid, String, Value);

struct Hub {
    database: RunDatabase,
    pool: Arc<Pool>,
    mailbox: Arc<Mailbox>,
    wakes: Arc<Wakes>,
}

impl Hub {
    async fn new() -> Result<Self> {
        let (database, pool) = subscribers_database().await?;
        let client = pool.get().await?;
        let owner = Uuid::new_v4();
        client
            .execute(
                "INSERT INTO users (id, email, name, password_hash)
                 VALUES ($1, 'native-completion@test.invalid', 'fixture', 'unused')",
                &[&owner],
            )
            .await?;
        client
            .execute(
                "INSERT INTO machines (id, owner_user_id) VALUES ($1, $3), ($2, $3)",
                &[&MACHINE, &FOREIGN, &owner],
            )
            .await?;
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'native-completion-fixture')",
                &[&PROJECT],
            )
            .await?;
        for id in [FIRST, SECOND] {
            client
                .execute(
                    "INSERT INTO sessions (id, external_id, machine_id, source, project_id)
                     VALUES ($1, $2, $3, 'codex', $4)",
                    &[&id, &id.to_string(), &MACHINE, &PROJECT],
                )
                .await?;
        }
        client
            .execute(
                "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ($1, 1, 'native-completion-fixture')",
                &[&DEPLOYMENT],
            )
            .await?;
        drop(client);
        pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
        let wakes = Arc::new(Wakes {
            delivered: Mutex::default(),
            fail_next: AtomicBool::default(),
            defer_next: AtomicBool::default(),
            pool: pool.clone(),
        });
        let mailbox = Arc::new(Mailbox::new(Arc::clone(&pool), wakes.clone()));
        Ok(Self {
            database,
            pool,
            mailbox,
            wakes,
        })
    }

    fn delivery(&self) -> NativeDelivery {
        self.delivery_with(Arc::default())
    }

    fn delivery_with(&self, waiter: Arc<CompletionWaiter>) -> NativeDelivery {
        NativeDelivery::new(self.pool.clone(), self.mailbox.clone(), MACHINE, waiter)
    }

    async fn run(
        &self,
        id: Uuid,
        machine: Uuid,
        status: &str,
        reason: Option<&str>,
        sessions: &[Uuid],
    ) -> Result<()> {
        let client = self.pool.get().await?;
        client
            .execute(
                "INSERT INTO agent_runs
                     (id, parent_session_id, machine_id, provider, prompt, status, terminal_reason)
                 VALUES ($1, $2, $3, 'codex', 'fixture', $4, $5)",
                &[&id, &FIRST, &machine, &status, &reason],
            )
            .await?;
        for session in sessions {
            client
                .execute(
                    "INSERT INTO completion_subscribers (completion_id, session_id) VALUES ($1, $2)",
                    &[&id, session],
                )
                .await?;
        }
        Ok(())
    }

    async fn subscribers(&self, id: Uuid) -> Result<Vec<Uuid>> {
        let client = self.pool.get().await?;
        let rows = client
            .query(
                "SELECT session_id FROM completion_subscribers
                 WHERE completion_id = $1 ORDER BY session_id",
                &[&id],
            )
            .await?;
        Ok(rows.iter().map(|row| row.get(0)).collect())
    }

    async fn notices(&self, id: Uuid) -> Result<Vec<Notice>> {
        let client = self.pool.get().await?;
        let rows = client
            .query(
                "SELECT to_session, content, metadata_json FROM inter_session_messages
                 WHERE message_type = 'completion_notification'
                   AND metadata_json::jsonb->>'completion_id' = $1
                 ORDER BY to_session, sent_at, id",
                &[&id.to_string()],
            )
            .await?;
        rows.iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?)))
            .collect()
    }

    /// Refuses every settlement until the returned owner connection drops the trigger.
    async fn refuse_settlement(&self) -> Result<Client> {
        let (owner, connection) = tokio_postgres::connect(self.database.url(), NoTls).await?;
        tokio::spawn(connection);
        owner
            .batch_execute(
                "CREATE FUNCTION refuse_native_completion() RETURNS trigger LANGUAGE plpgsql AS $$
                     BEGIN RAISE EXCEPTION 'fixture refused settlement'; END $$;
                 CREATE TRIGGER refuse_native_completion BEFORE DELETE ON completion_subscribers
                     FOR EACH ROW EXECUTE FUNCTION refuse_native_completion();",
            )
            .await?;
        Ok(owner)
    }
}

fn oracle(case_id: &str) -> Value {
    let corpus: Value = serde_json::from_str(include_str!(
        "../../../../tests/contracts/agents_completion/cases/terminal_delivery.json"
    ))
    .unwrap();
    corpus["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["id"] == case_id)
        .unwrap_or_else(|| panic!("missing recorded completion case {case_id}"))
        .clone()
}

#[tokio::test]
async fn native_delivery_wakes_queued_sessions_and_refuses_an_unreadable_one() -> Result<()> {
    let hub = Hub::new().await?;
    hub.run(RUN, MACHINE, "success", None, &[FIRST, SECOND])
        .await?;
    let mut extensions = Extensions::new();
    let registry = RecoveryRegistry::default();
    let (port, _retry) = NativePort::new();
    extensions.insert(registry.clone());
    extensions.insert(port.clone());
    let wakes: Arc<dyn WakeDispatcher> = hub.wakes.clone();
    extensions.insert(wakes);
    let ctx = FamilyContext::unconfigured();
    install(&ctx, &mut extensions, hub.pool.clone(), MACHINE);
    assert!(port.live().is_none(), "the default serves through Python");
    let steps = registry.freeze();
    let [step] = steps.as_slice() else {
        panic!("expected one completion recovery step");
    };
    assert_eq!(step.slot, RecoverySlot::CompletionSubscriberRecovery);
    assert_eq!(step.timing, StepTiming::EveryStart);
    let barrier = BarrierOutcome {
        queued_session_ids: vec![FIRST.to_string()],
        session_recovery_safe: true,
        ..BarrierOutcome::fail_closed()
    };
    let result = step
        .step
        .run(
            &ctx,
            StepInput {
                spawn: SpawnKind::FirstStart,
                restart_horizon_ms: 0,
                drain: None,
                outcome: Some(&barrier),
                barrier: None,
                barrier_complete: Some(true),
            },
        )
        .await;
    assert_eq!(result, Ok(StepOutput::Done));
    assert_eq!(hub.notices(RUN).await?.len(), 2);
    // The dispatcher decides whether a queued session is idle; delivery wakes it like any other.
    assert_eq!(hub.wakes.sessions(), [FIRST, SECOND]);

    // An unreadable ID could name any session, so nobody is woken and every row stays owed.
    let owed = Uuid::new_v4();
    hub.run(owed, MACHINE, "success", None, &[FIRST, SECOND])
        .await?;
    let unreadable = BarrierOutcome {
        queued_session_ids: vec![FIRST.to_string(), "not-a-session".to_owned()],
        ..barrier.clone()
    };
    let result = step
        .step
        .run(
            &ctx,
            StepInput {
                spawn: SpawnKind::Respawn,
                restart_horizon_ms: 0,
                drain: None,
                outcome: Some(&unreadable),
                barrier: None,
                barrier_complete: Some(true),
            },
        )
        .await;
    assert!(result.is_err(), "an unreadable ID became {result:?}");
    assert!(hub.notices(owed).await?.is_empty());
    assert_eq!(hub.subscribers(owed).await?.len(), 2);
    assert_eq!(hub.wakes.sessions(), [FIRST, SECOND]);
    Ok(())
}

#[tokio::test]
async fn native_delivery_matches_the_recorded_plain_and_signoff_notices() -> Result<()> {
    let hub = Hub::new().await?;
    let delivery = hub.delivery();
    let recorded = oracle("delivery-plain-result-persists-its-message");
    hub.run(RUN, MACHINE, "success", None, &[FIRST]).await?;
    let message = recorded["input"]["message"].as_str().unwrap();
    let plain = CompletionHandoff::Existing {
        run_id: RUN,
        message: Some(message.to_owned()),
    };
    delivery.deliver(&plain).await?;
    delivery.deliver(&plain).await?;
    let row = &recorded["expect"]["rows"]["inter_session_messages"][0];
    let mut expected: Value = serde_json::from_str(
        &row["metadata"]
            .as_str()
            .unwrap()
            .replace("@run@", &RUN.to_string()),
    )?;
    // The Existing worker entry supplies the stored error, even when it is null.
    expected["error"] = Value::Null;
    // Routing state is separate from the notice fields recorded by the Python oracle.
    let mut notices = hub.notices(RUN).await?;
    for (_, _, metadata) in &mut notices {
        let wake_requested = metadata.as_object_mut().unwrap().remove("wake_requested");
        assert_eq!(wake_requested, Some(Value::Bool(true)));
    }
    assert_eq!(notices, vec![(FIRST, message.into(), expected)]);
    assert!(hub.subscribers(RUN).await?.is_empty());

    let signed = Uuid::new_v4();
    hub.run(signed, MACHINE, "success", None, &[SECOND]).await?;
    let recorded = oracle("delivery-signoff-message-is-the-persisted-content");
    let signoff = recorded["input"]["result"]["signoff_message"]
        .as_str()
        .unwrap();
    let (result, message) = compose_exit(
        signed,
        &ExitFacts {
            signoff: Some(signoff),
            ..ExitFacts::default()
        },
    );
    delivery
        .deliver(&CompletionHandoff::Composed {
            run_id: signed,
            result: Some(result),
            message,
        })
        .await?;
    let notices = hub.notices(signed).await?;
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].1, signoff);
    assert_eq!(notices[0].2["signoff_message"], signoff);
    assert_eq!(hub.wakes.sessions(), [FIRST, SECOND]);
    Ok(())
}

#[tokio::test]
async fn native_delivery_recovers_a_terminal_run_after_restart_once() -> Result<()> {
    let hub = Hub::new().await?;
    let foreign = Uuid::new_v4();
    hub.run(RUN, MACHINE, "error", None, &[FIRST, SECOND])
        .await?;
    hub.run(foreign, FOREIGN, "success", None, &[FIRST]).await?;
    let mut untouched = Vec::new();
    for machine in [MACHINE, FOREIGN] {
        for (status, reason) in [("cancelled", Some("daemon_stop")), ("running", None)] {
            let id = Uuid::new_v4();
            hub.run(id, machine, status, reason, &[FIRST]).await?;
            untouched.push(id);
        }
    }

    hub.delivery().recover().await?;
    hub.delivery().recover().await?;
    assert!(hub.subscribers(RUN).await?.is_empty());
    assert_eq!(hub.notices(RUN).await?.len(), 2);
    // One wake covers both notices of the first session.
    assert_eq!(hub.wakes.sessions(), [FIRST, SECOND]);
    for id in untouched {
        assert_eq!(hub.subscribers(id).await?, [FIRST]);
        assert!(hub.notices(id).await?.is_empty());
    }
    assert!(hub.subscribers(foreign).await?.is_empty());
    assert_eq!(hub.notices(foreign).await?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn native_delivery_settles_a_preexisting_notice_without_a_second_wake() -> Result<()> {
    let hub = Hub::new().await?;
    hub.run(RUN, MACHINE, "success", None, &[FIRST]).await?;
    let result = json!({"status": "success", "run_id": RUN, "signoff_message": "Done"});
    hub.mailbox
        .write_completion_notice(FIRST, RUN, result.as_object().unwrap(), "Done")
        .await?;
    let original = hub.notices(RUN).await?;

    hub.delivery().recover().await?;
    assert_eq!(hub.notices(RUN).await?, original);
    assert!(hub.subscribers(RUN).await?.is_empty());
    assert!(hub.wakes.sessions().is_empty());
    Ok(())
}

#[tokio::test]
async fn native_delivery_retries_a_failed_settlement_without_an_extra_row() -> Result<()> {
    let hub = Hub::new().await?;
    hub.run(RUN, MACHINE, "success", None, &[FIRST]).await?;
    let owner = hub.refuse_settlement().await?;
    let delivery = hub.delivery();
    let failure = delivery.recover().await;
    assert!(failure.is_err());
    assert_eq!(hub.subscribers(RUN).await?, [FIRST]);
    assert!(hub.notices(RUN).await?.is_empty());
    assert!(hub.wakes.sessions().is_empty());
    owner
        .batch_execute("DROP TRIGGER refuse_native_completion ON completion_subscribers")
        .await?;

    delivery.recover().await?;
    delivery.recover().await?;
    assert!(hub.subscribers(RUN).await?.is_empty());
    assert_eq!(hub.notices(RUN).await?.len(), 1);
    assert_eq!(hub.wakes.sessions(), [FIRST]);
    Ok(())
}

#[tokio::test]
async fn native_delivery_recovers_after_a_locked_run_times_out() -> Result<()> {
    let hub = Hub::new().await?;
    hub.run(RUN, MACHINE, "success", None, &[FIRST]).await?;
    let (mut owner, connection) = tokio_postgres::connect(hub.database.url(), NoTls).await?;
    tokio::spawn(connection);
    let lock = owner.transaction().await?;
    lock.query_one(
        "SELECT id FROM agent_runs WHERE id = $1 FOR UPDATE",
        &[&RUN],
    )
    .await?;

    let delivery = hub.delivery();
    let deadline = Instant::now() + Duration::from_millis(750);
    assert!(delivery.recover_before(&[], deadline).await.is_err());
    assert!(Instant::now() >= deadline);
    assert_eq!(hub.subscribers(RUN).await?, [FIRST]);
    assert!(hub.notices(RUN).await?.is_empty());
    assert!(hub.wakes.sessions().is_empty());
    lock.rollback().await?;

    delivery.recover().await?;
    assert!(hub.subscribers(RUN).await?.is_empty());
    assert_eq!(hub.notices(RUN).await?.len(), 1);
    assert_eq!(hub.wakes.sessions(), [FIRST]);
    Ok(())
}

#[tokio::test]
async fn native_delivery_refuses_revoked_superseded_and_rebound_authority() -> Result<()> {
    let hub = Hub::new().await?;
    hub.run(RUN, MACHINE, "success", None, &[FIRST]).await?;
    let delivery = hub.delivery();
    let first = hub.pool.capture_fence();
    hub.pool.revoke_fence();
    let revoked = first.clone().scope(delivery.recover()).await;
    assert!(matches!(revoked, Err(TransactionError::Stale(_))));

    let client = hub.pool.get().await?;
    client
        .execute(
            "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
            &[&DEPLOYMENT],
        )
        .await?;
    drop(client);
    hub.pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
    let superseded = delivery.recover().await;
    assert!(matches!(superseded, Err(TransactionError::Stale(_))));

    hub.pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));
    let previous = tokio::spawn(async move { first.scope(delivery.recover()).await }).await?;
    assert!(matches!(previous, Err(TransactionError::Stale(_))));
    assert_eq!(hub.subscribers(RUN).await?, [FIRST]);
    assert!(hub.notices(RUN).await?.is_empty());
    assert!(hub.wakes.sessions().is_empty());
    hub.delivery().recover().await?;
    assert!(hub.subscribers(RUN).await?.is_empty());
    assert_eq!(hub.notices(RUN).await?.len(), 1);
    Ok(())
}
