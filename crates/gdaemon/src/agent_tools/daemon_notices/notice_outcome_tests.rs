use std::collections::BTreeMap;
use std::fmt::Debug;
use std::future::pending;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Result, ensure};
use gobby_agents::messaging::admission::{
    DefinitionFacts, RECIPIENT_REFUSED, Resolution, SeatFacts, SendFacts,
};
use gobby_agents::messaging::mailbox::{Message, WakeDispatcher, WakeOutcome};
use gobby_core::domain_error::DomainError;
use gobby_core::hub_identity::system_session_external_id;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::PoolSettings;
use gobby_core::route_family::BoxFut;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{
    DbUrlError, GuardMode, check_test_hub, database_url_for_tests,
};
use serde_json::json;
use tracing::field::{Field, Visit};
use tracing::instrument::WithSubscriber;
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

use super::{Arc, DateTime, Instant, Pool, Utc, Uuid, system_session_id};
use super::{Mailbox, MessagingService, Notice, SendMessage, StopFlag, Target, ToolCaller};
use super::{MailboxFacts, MailboxNotices};

const MACHINE: Uuid = Uuid::from_u128(0xe1940000_0000_4000_8000_000000000001);
const PROJECT: Uuid = Uuid::from_u128(0xe1940000_0000_4000_8000_000000000002);
const DELIVERED: Uuid = Uuid::from_u128(0xe1940000_0000_4000_8000_000000000003);
const DECLINED: Uuid = Uuid::from_u128(0xe1940000_0000_4000_8000_000000000004);
const SLOW: Uuid = Uuid::from_u128(0xe1940000_0000_4000_8000_000000000005);
const CONSUMED: Uuid = Uuid::from_u128(0xe1940000_0000_4000_8000_000000000006);
const ACCEPTED: [Uuid; 4] = [DELIVERED, DECLINED, SLOW, CONSUMED];
const DECLINE_REASON: &str = "fixture_decline";
const DEADLINE: Duration = Duration::from_secs(4);

struct Dispatcher {
    stall: bool,
    fail: AtomicBool,
    batches: Mutex<Vec<Vec<Uuid>>>,
    answers: Mutex<Vec<WakeOutcome>>,
}

impl WakeDispatcher for Dispatcher {
    fn dispatch<'a>(
        &'a self,
        messages: &'a [Message],
    ) -> BoxFut<'a, Result<Vec<WakeOutcome>, DomainError>> {
        Box::pin(async move {
            self.batches
                .lock()
                .unwrap()
                .push(messages.iter().map(|message| message.to_session).collect());
            if self.fail.load(Ordering::Relaxed) {
                return Err(DomainError::internal(std::io::Error::other(
                    "fixture worker job failed",
                )));
            }
            let mut outcomes = Vec::new();
            for message in messages.iter().filter(|message| message.to_session != SLOW) {
                let delivered = message.to_session != DECLINED;
                let details = if delivered {
                    json!({})
                } else {
                    json!({"error_code": DECLINE_REASON})
                };
                outcomes.push(WakeOutcome {
                    message_id: message.id,
                    session_id: message.to_session,
                    delivered,
                    details,
                });
            }
            self.answers.lock().unwrap().extend(outcomes.clone());
            if self.stall && messages.iter().any(|message| message.to_session == SLOW) {
                // Immediate outcomes are ready. This batch port returns only after all answers.
                pending::<()>().await;
            }
            Ok(outcomes)
        })
    }
}

struct Rig {
    notices: MailboxNotices,
    mailbox: Arc<Mailbox>,
    dispatcher: Arc<Dispatcher>,
    pool: Arc<Pool>,
    database: RunDatabase,
}

impl Rig {
    async fn open(stall: bool) -> Result<Option<Self>> {
        let url = match database_url_for_tests() {
            Ok(url) => url,
            Err(DbUrlError::Unset) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
        ensure!(
            guard.mode == GuardMode::TestHub,
            "use the isolated test hub"
        );
        let database = tokio::task::spawn_blocking(move || {
            let identity = schema_identity();
            start_migrated_run_database(
                &guard,
                identity.runner_protocol_version,
                &identity.root_hash,
                |url| {
                    let mut client = connect_readwrite_without_grant(url)?;
                    SchemaRunner::new(&mut client, "public")?.apply()?;
                    Ok(())
                },
            )
        })
        .await??;
        let pool = Arc::new(Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-notice-outcome-test".into(),
                acquire_timeout: Duration::from_secs(2),
            },
        )?);
        seed_recipients(&pool).await?;
        let dispatcher = Arc::new(Dispatcher {
            stall,
            fail: AtomicBool::new(false),
            batches: Mutex::new(Vec::new()),
            answers: Mutex::new(Vec::new()),
        });
        let mailbox = Arc::new(Mailbox::new(Arc::clone(&pool), dispatcher.clone()));
        let notices = MailboxNotices {
            messaging: MessagingService::new(
                Arc::clone(&mailbox),
                Arc::new(MailboxFacts(Arc::clone(&pool))),
                MACHINE,
            ),
            sender: system_session_id(MACHINE),
        };
        Ok(Some(Self {
            notices,
            mailbox,
            dispatcher,
            pool,
            database,
        }))
    }

    async fn send(&self, notice: Notice, generation: DateTime<Utc>, stop: &StopFlag) {
        let back_fence = (notice == Notice::Back).then_some((generation, stop));
        self.notices
            .send_notice(notice, Instant::now() + DEADLINE, back_fence)
            .await;
    }

    async fn rows(&self) -> Result<BTreeMap<Uuid, (Uuid, bool)>> {
        let rows = self
            .pool
            .get()
            .await?
            .query(
                "SELECT to_session, id, delivered_at IS NOT NULL
                 FROM inter_session_messages WHERE message_type = 'daemon_notice'",
                &[],
            )
            .await?;
        let by_recipient: BTreeMap<_, _> = rows
            .iter()
            .map(|row| (row.get(0), (row.get(1), row.get(2))))
            .collect();
        assert_eq!(rows.len(), by_recipient.len(), "duplicate notice rows");
        Ok(by_recipient)
    }

    async fn model_row_consumed_before_wake_query(&self) -> Result<()> {
        // There is no hook/barrier between commit and selection of wake-owed rows.
        // Give the committed fixture row the same delivery state a hook read would leave.
        let url = self.database.url().to_owned();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let mut client = connect_readwrite_without_grant(&url)?;
            client.batch_execute(&format!(
                "CREATE FUNCTION fixture_consume_notice() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN
                     IF NEW.message_type = 'daemon_notice' AND NEW.to_session = TG_ARGV[0]::uuid THEN
                         NEW.delivered_at := clock_timestamp();
                     END IF;
                     RETURN NEW;
                 END;
                 $$;
                 CREATE TRIGGER fixture_consume_notice BEFORE INSERT ON inter_session_messages
                 FOR EACH ROW EXECUTE FUNCTION fixture_consume_notice('{CONSUMED}');"
            ))?;
            Ok(())
        })
        .await?
    }
}

async fn seed_recipients(pool: &Pool) -> Result<()> {
    let client = pool.get().await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'notice-fixture')",
            &[&PROJECT],
        )
        .await?;
    client
        .execute(
            "WITH owner AS (
                 INSERT INTO users (id, email, name, password_hash)
                 VALUES (gen_random_uuid(), 'notice@example.test', 'Fixture owner', 'unused')
                 RETURNING id
             ) INSERT INTO machines (id, owner_user_id) SELECT $1, id FROM owner",
            &[&MACHINE],
        )
        .await?;
    client
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
             SELECT id, id::text, $1::uuid, 'codex', $2::uuid, seq, 'idle'
             FROM unnest($3::uuid[]) WITH ORDINALITY AS seat(id, seq)
             UNION ALL SELECT $4::uuid, $5::text, $1, 'system', $2, 5, 'active'",
            &[
                &MACHINE,
                &PROJECT,
                &ACCEPTED.as_slice(),
                &system_session_id(MACHINE),
                &system_session_external_id(MACHINE),
            ],
        )
        .await?;
    Ok(())
}

#[derive(Debug, Default)]
struct Fields(BTreeMap<String, String>);

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().to_owned(), value.to_owned());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        self.record_str(field, &format!("{value:?}"));
    }
}

#[derive(Clone, Default)]
struct Events(Arc<Mutex<Vec<Fields>>>);

impl<S: Subscriber> Layer<S> for Events {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        if event.metadata().target().starts_with("gobby.") {
            let mut fields = Fields::default();
            event.record(&mut fields);
            self.0.lock().unwrap().push(fields);
        }
    }
}

async fn logged_outcome_count(notice: Notice, stall: bool) -> Result<Option<usize>> {
    let Some(rig) = Rig::open(stall).await? else {
        return Ok(None);
    };
    if !stall {
        rig.pool
            .get()
            .await?
            .execute(
                "UPDATE sessions SET status = 'closed' WHERE id = $1",
                &[&SLOW],
            )
            .await?;
    }
    rig.model_row_consumed_before_wake_query().await?;
    let events = Events::default();
    rig.send(notice, Utc::now(), &StopFlag::new())
        .with_subscriber(tracing_subscriber::registry().with(events.clone()))
        .await;

    let unanswered = &["deadline", "unknown"][..];
    let expected: &[(Uuid, &[&str])] = if stall {
        &[
            (DELIVERED, unanswered),
            (DECLINED, unanswered),
            (SLOW, unanswered),
            (CONSUMED, &["mailbox_consumed"]),
        ]
    } else {
        &[
            (DELIVERED, &["delivered"]),
            (DECLINED, &[DECLINE_REASON]),
            (CONSUMED, &["mailbox_consumed"]),
        ]
    };
    let rows = rig.rows().await?;
    let accepted: Vec<_> = expected.iter().map(|&(session, _)| session).collect();
    assert_eq!(rows.keys().copied().collect::<Vec<_>>(), accepted);
    assert!(rows[&CONSUMED].1, "fixture row must already be consumed");
    let mut batches = rig.dispatcher.batches.lock().unwrap().clone();
    for batch in &mut batches {
        batch.sort_unstable();
    }
    let owed: Vec<_> = accepted.into_iter().filter(|&id| id != CONSUMED).collect();
    assert_eq!(batches, [owed]);
    let answers = rig.dispatcher.answers.lock().unwrap();
    assert!(answers.iter().any(|answer| answer.delivered));
    assert!(answers.iter().any(|answer| !answer.delivered));

    let kind = format!("{notice:?}");
    let records = events.0.lock().unwrap();
    let outcomes: Vec<_> = records
        .iter()
        .filter(|Fields(fields)| {
            fields
                .get("notice")
                .is_some_and(|observed| observed.eq_ignore_ascii_case(&kind))
                && fields.contains_key("session_id")
                && fields.contains_key("message_id")
                && fields.contains_key("reason")
        })
        .collect();
    for &(session, reasons) in expected {
        let session_id = session.to_string();
        let message_id = rows[&session].0.to_string();
        let matching: Vec<_> = outcomes
            .iter()
            .filter(|Fields(fields)| fields["session_id"] == session_id)
            .collect();
        assert_eq!(matching.len(), 1, "{notice:?} {session_id}: {records:?}");
        let Fields(fields) = matching[0];
        assert_eq!(fields["message_id"], message_id, "{records:?}");
        assert!(reasons.contains(&fields["reason"].as_str()), "{records:?}");
    }
    Ok(Some(outcomes.len()))
}

#[tokio::test]
async fn daemon_back_logs_one_outcome_per_accepted_recipient() -> Result<()> {
    if let Some(count) = logged_outcome_count(Notice::Back, true).await? {
        assert_eq!(count, 4);
    }
    Ok(())
}

/// HOLD wakes nobody: each recipient keeps one unread row, and its log line says so.
#[tokio::test]
async fn daemon_hold_queues_one_row_per_accepted_recipient_without_a_wake() -> Result<()> {
    let Some(rig) = Rig::open(false).await? else {
        return Ok(());
    };
    let events = Events::default();
    rig.send(Notice::Hold, Utc::now(), &StopFlag::new())
        .with_subscriber(tracing_subscriber::registry().with(events.clone()))
        .await;

    assert!(rig.dispatcher.batches.lock().unwrap().is_empty());
    let rows = rig.rows().await?;
    assert_eq!(rows.keys().copied().collect::<Vec<_>>(), ACCEPTED);
    let expected: Vec<_> = rows
        .iter()
        .map(|(session, (message, delivered))| {
            assert!(!delivered, "{session} must keep its notice unread");
            (
                session.to_string(),
                message.to_string(),
                "queued".to_owned(),
            )
        })
        .collect();
    let records = events.0.lock().unwrap();
    let mut outcomes: Vec<_> = records
        .iter()
        .filter(|Fields(fields)| fields.contains_key("message_id"))
        .map(|Fields(fields)| {
            let field = |name: &str| fields[name].clone();
            (field("session_id"), field("message_id"), field("reason"))
        })
        .collect();
    outcomes.sort_unstable();
    assert_eq!(outcomes, expected, "{records:?}");
    Ok(())
}

#[tokio::test]
async fn notice_batch_completed_logs_delivered_and_declined() -> Result<()> {
    if let Some(count) = logged_outcome_count(Notice::Back, false).await? {
        assert_eq!(count, 3);
    }
    Ok(())
}

#[tokio::test]
async fn notice_batch_dispatch_error_logs_one_failure_per_owed_recipient() -> Result<()> {
    let Some(rig) = Rig::open(false).await? else {
        return Ok(());
    };
    rig.dispatcher.fail.store(true, Ordering::Relaxed);
    let events = Events::default();
    rig.send(Notice::Back, Utc::now(), &StopFlag::new())
        .with_subscriber(tracing_subscriber::registry().with(events.clone()))
        .await;

    let rows = rig.rows().await?;
    assert_eq!(rows.keys().copied().collect::<Vec<_>>(), ACCEPTED);
    assert_eq!(rig.dispatcher.batches.lock().unwrap().len(), 1);
    let records = events.0.lock().unwrap();
    let outcomes: Vec<_> = records
        .iter()
        .filter(|Fields(fields)| fields.contains_key("message_id"))
        .collect();
    assert_eq!(outcomes.len(), rows.len(), "records seen: {records:?}");
    for (session_id, (message_id, _)) in rows {
        let message_id = message_id.to_string();
        let matching: Vec<_> = outcomes
            .iter()
            .filter(|Fields(fields)| fields["message_id"] == message_id)
            .collect();
        assert_eq!(matching.len(), 1, "{message_id}: {records:?}");
        let Fields(fields) = matching[0];
        assert_eq!(fields["notice"], "Back");
        assert_eq!(fields["session_id"], session_id.to_string());
        assert_eq!(fields["reason"], "failed");
    }
    Ok(())
}

#[tokio::test]
async fn dispatch_timeout_keeps_durable_rows() -> Result<()> {
    let Some(rig) = Rig::open(true).await? else {
        return Ok(());
    };
    rig.send(Notice::Back, Utc::now(), &StopFlag::new()).await;
    assert_eq!(rig.dispatcher.batches.lock().unwrap().len(), 1);
    for session in ACCEPTED {
        let pending = rig.mailbox.pending(session).await?;
        assert_eq!(pending.len(), 1, "{session} must retain its durable notice");
        assert_eq!(pending[0].message_type, "daemon_notice");
        assert!(pending[0].delivered_at.is_none());
    }
    Ok(())
}

#[tokio::test]
async fn back_superseded_by_same_generation_hold_writes_no_rows_or_wakes() -> Result<()> {
    let Some(rig) = Rig::open(false).await? else {
        return Ok(());
    };
    let generation = Utc::now();
    let stop = StopFlag::new();
    rig.send(Notice::Hold, generation, &stop).await;
    let hold_rows = rig.rows().await?;
    assert_eq!(hold_rows.len(), ACCEPTED.len());
    rig.dispatcher.batches.lock().unwrap().clear();

    rig.send(Notice::Back, generation, &stop).await;
    assert_eq!(rig.rows().await?, hold_rows);
    assert!(rig.dispatcher.batches.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn back_fenced_by_stop_writes_no_rows_or_wakes() -> Result<()> {
    let Some(rig) = Rig::open(false).await? else {
        return Ok(());
    };
    let stop = StopFlag::new();
    stop.set();
    rig.send(Notice::Back, Utc::now(), &stop).await;
    assert!(rig.rows().await?.is_empty());
    assert!(rig.dispatcher.batches.lock().unwrap().is_empty());
    Ok(())
}

struct RestrictedRecipient;

impl SendFacts for RestrictedRecipient {
    fn resolve<'a>(
        &'a self,
        _: Uuid,
        _: &'a Target,
        _: Option<Uuid>,
    ) -> BoxFut<'a, Result<Resolution, DomainError>> {
        Box::pin(async {
            Ok(Resolution {
                target: "session".into(),
                target_id: Some(DECLINED),
                recipients: vec![DECLINED],
                fanout: false,
                selector: Default::default(),
            })
        })
    }

    fn seats<'a>(
        &'a self,
        _: Uuid,
        _: &'a [Uuid],
    ) -> BoxFut<'a, Result<Vec<SeatFacts>, DomainError>> {
        Box::pin(async {
            Ok(vec![
                SeatFacts {
                    session_id: DELIVERED,
                    operator_terminal: false,
                    definition: None,
                },
                SeatFacts {
                    session_id: DECLINED,
                    operator_terminal: false,
                    definition: Some(DefinitionFacts {
                        message_sender_capabilities: vec!["fixture_permission".into()],
                        ..DefinitionFacts::default()
                    }),
                },
            ])
        })
    }
}

#[tokio::test]
async fn recipient_refused_by_admission_gets_no_row_or_wake() -> Result<()> {
    let Some(rig) = Rig::open(false).await? else {
        return Ok(());
    };
    // The notice sender is exempt. Exercise real admission with an ordinary session caller.
    let messaging = MessagingService::new(
        Arc::clone(&rig.mailbox),
        Arc::new(RestrictedRecipient),
        MACHINE,
    );
    let result = messaging
        .send(SendMessage {
            caller: ToolCaller::Session {
                session_id: DELIVERED.to_string(),
                user_id: None,
                project_id: PROJECT.to_string(),
            },
            from_session: DELIVERED,
            target: Target::Session(DECLINED.to_string()),
            content: "fixture message".into(),
            wake: Some(true),
            priority: "normal".into(),
            message_type: "message".into(),
            metadata: None,
            project_id: None,
        })
        .await?;
    assert_eq!(result.error_code, Some(RECIPIENT_REFUSED));
    assert!(result.message_ids.is_empty());
    assert!(rig.mailbox.pending(DECLINED).await?.is_empty());
    assert!(rig.dispatcher.batches.lock().unwrap().is_empty());
    Ok(())
}
