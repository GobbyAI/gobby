//! The hub-backed answer ledger does to a stored answer what Python's `DecisionAnswerStore`
//! (`src/gobby/storage/decision_answers.py`) does. `fixtures/decision_answers.json` records
//! that class over an isolated hub: one planted answer per transition, and one mixed listing.
//! The rows here are planted with the recorded metadata.

#[path = "common/captures.rs"]
mod captures;
#[path = "common/hub.rs"]
mod hub;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use gobby_comms::answer_ledger::{AnswerTurns, HubAnswerLedger, TurnOutcome};
use gobby_comms::store::StoreError;
use gobby_comms::telegram_decisions::AnswerLedger;
use hub::Fixture;
use serde_json::{Value, json};
use uuid::Uuid;

const MACHINE: Uuid = Uuid::from_u128(0xa5e00000_0000_4000_8000_0000000000c2);
const OTHER_MACHINE: Uuid = Uuid::from_u128(0xa5e00000_0000_4000_8000_0000000000c4);
const ASKER: Uuid = Uuid::from_u128(0xa5e00000_0000_4000_8000_0000000000a1);
const REMOTE_ASKER: Uuid = Uuid::from_u128(0xa5e00000_0000_4000_8000_0000000000a2);
const CHANNEL: Uuid = Uuid::from_u128(0xa5e00000_0000_4000_8000_0000000000b1);

const PARENT_ROWS: &str = "
INSERT INTO users (id, email, name, password_hash)
VALUES ('a5e00000-0000-4000-8000-0000000000c1', 'answer-ledger@test.local', 'test', 'x');
INSERT INTO machines (id, hostname, owner_user_id) VALUES
  ('a5e00000-0000-4000-8000-0000000000c2', 'answers-here',
   'a5e00000-0000-4000-8000-0000000000c1'),
  ('a5e00000-0000-4000-8000-0000000000c4', 'answers-elsewhere',
   'a5e00000-0000-4000-8000-0000000000c1');
INSERT INTO projects (id, name)
VALUES ('a5e00000-0000-4000-8000-0000000000c3', 'answer-ledger');
INSERT INTO sessions (id, external_id, machine_id, source, project_id) VALUES
  ('a5e00000-0000-4000-8000-0000000000a1', 'comms:here',
   'a5e00000-0000-4000-8000-0000000000c2', 'comms', 'a5e00000-0000-4000-8000-0000000000c3'),
  ('a5e00000-0000-4000-8000-0000000000a2', 'comms:elsewhere',
   'a5e00000-0000-4000-8000-0000000000c4', 'comms', 'a5e00000-0000-4000-8000-0000000000c3');
INSERT INTO comms_channels (id, channel_type, name)
VALUES ('a5e00000-0000-4000-8000-0000000000b1', 'telegram', 'answers');
";

struct Hub {
    db: Fixture,
    ledger: Arc<HubAnswerLedger>,
}

impl Hub {
    /// `None` when no test hub is configured.
    async fn open() -> Result<Option<Self>> {
        let Some(db) = Fixture::open().await? else {
            return Ok(None);
        };
        db.client.batch_execute(PARENT_ROWS).await?;
        let ledger = Arc::new(HubAnswerLedger::new(db.pool.clone(), MACHINE));
        Ok(Some(Self { db, ledger }))
    }

    /// An answer named by its content and its open mailbox row to `asker`, `age` seconds into
    /// the test's clock.
    async fn plant(&self, name: &str, asker: Uuid, metadata: &Value, age: i64) -> Result<Uuid> {
        let id = Uuid::new_v4();
        let at: DateTime<Utc> =
            DateTime::from_timestamp(1_790_000_000 + age, 0).context("a planted instant")?;
        self.db
            .client
            .execute(
                "INSERT INTO comms_messages \
                   (id, channel_id, direction, content, platform_message_id, session_id, \
                    status, metadata_json, created_at) \
                 VALUES ($1, $2, 'inbound', $3, $4, $5, 'received', $6, $7)",
                &[&id, &CHANNEL, &name, &id.to_string(), &asker, metadata, &at],
            )
            .await
            .context("plant an answer")?;
        self.db
            .client
            .execute(
                "INSERT INTO inter_session_messages \
                   (id, from_session, to_session, content, sent_at, message_type) \
                 VALUES ($1, $2, $2, $3, $4, 'telegram_message')",
                &[&id, &asker, &name, &at],
            )
            .await
            .context("plant its mailbox row")?;
        Ok(id)
    }

    async fn metadata(&self, id: Uuid) -> Result<Value> {
        let row = self
            .db
            .client
            .query_one(
                "SELECT metadata_json FROM comms_messages WHERE id = $1",
                &[&id],
            )
            .await?;
        Ok(row.try_get(0)?)
    }

    /// The mailbox row without its delivery instant, and whether it has one.
    async fn mailbox(&self, id: Uuid) -> Result<(Value, bool)> {
        let row = self
            .db
            .client
            .query_one(
                "SELECT to_jsonb(m) - 'delivered_at', delivered_at IS NOT NULL \
                 FROM inter_session_messages m WHERE id = $1",
                &[&id],
            )
            .await?;
        Ok((row.try_get(0)?, row.try_get(1)?))
    }

    /// Runs one recorded call and reports whether it changed the answer.
    async fn call(&self, id: Uuid, call: &str, args: &Value) -> Result<bool> {
        let attempt = args["attempt"].as_i64().unwrap_or_default();
        let text = |key: &str| args[key].as_str().unwrap_or_default();
        let answered = match call {
            "claim" => return Ok(self.ledger.claim_answer(id, attempt, text("epoch")).await?),
            "block" => self.ledger.block_answer(id, attempt).await?,
            "settle" => {
                let outcome = match text("outcome") {
                    "delivered" => TurnOutcome::Delivered,
                    "failed" => TurnOutcome::Failed,
                    "in_doubt" => TurnOutcome::InDoubt,
                    other => bail!("unknown recorded outcome {other}"),
                };
                self.ledger.settle_answer(id, attempt, outcome).await?
            }
            "retry" => {
                self.ledger
                    .consume_retry(id, attempt, text("clicked_by"))
                    .await?
            }
            "sweep" => self
                .ledger
                .sweep_in_doubt_answers(text("epoch"))
                .await?
                .into_iter()
                .find(|answer| answer.id == id),
            "mark_shown" => {
                self.ledger.mark_status_shown(id, text("key")).await?;
                return Ok(true);
            }
            "advance" => {
                let generation = args["generation"]
                    .as_u64()
                    .context("a recorded generation")?;
                return Ok(self
                    .ledger
                    .advance_answered_generation(id, generation)
                    .await?);
            }
            other => bail!("unknown recorded call {other}"),
        };
        if let Some(answer) = &answered {
            assert_eq!(
                answer.metadata_json,
                self.metadata(id).await?,
                "{call} returns the row it stored"
            );
        }
        Ok(answered.is_some())
    }
}

fn recorded() -> Result<Value> {
    Ok(serde_json::from_str(include_str!(
        "fixtures/decision_answers.json"
    ))?)
}

fn array<'a>(value: &'a Value, key: &str) -> Result<&'a Vec<Value>> {
    value[key]
        .as_array()
        .with_context(|| format!("the recording has {key}"))
}

/// Replays every recorded case of `calls`: same verdict, same stored metadata, and the
/// mailbox row closed exactly when Python closed it, with no other column changed.
async fn replays(calls: &[&str]) -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    let recorded = recorded()?;
    let mut seen = BTreeSet::new();
    let mut differences = Vec::new();
    for (age, case) in (0..).zip(array(&recorded, "cases")?) {
        let call = case["call"].as_str().context("a recorded call")?;
        if !calls.contains(&call) {
            continue;
        }
        seen.insert(call);
        let name = case["name"].as_str().context("a recorded name")?;
        let id = hub.plant(name, ASKER, &case["metadata"], age).await?;
        let (mailbox, _) = hub.mailbox(id).await?;

        let changed = hub.call(id, call, &case["args"]).await?;
        let (kept, closed) = hub.mailbox(id).await?;
        assert_eq!(
            kept, mailbox,
            "{name}: only the delivery instant may change"
        );
        let native = json!([changed, hub.metadata(id).await?, closed]);
        let python = json!([case["changed"], case["stored"], case["mailbox_closed"]]);
        if native != python {
            differences.push(format!("{name}: native {native}, Python {python}"));
        }
        hub.db
            .client
            .execute("DELETE FROM comms_messages WHERE id = $1", &[&id])
            .await?;
    }
    assert_eq!(seen.len(), calls.len(), "the recording covers {calls:?}");
    assert!(differences.is_empty(), "{}", differences.join("\n"));
    Ok(())
}

#[tokio::test]
async fn a_claim_or_a_block_starts_or_refuses_an_answer_as_python_does() -> Result<()> {
    replays(&["claim", "block"]).await
}

#[tokio::test]
async fn a_turn_settles_only_the_attempt_it_started() -> Result<()> {
    replays(&["settle"]).await
}

#[tokio::test]
async fn only_a_failed_or_doubtful_answer_is_retried() -> Result<()> {
    replays(&["retry"]).await
}

#[tokio::test]
async fn answers_of_another_epoch_become_doubtful() -> Result<()> {
    replays(&["sweep"]).await
}

#[tokio::test]
async fn the_shown_status_and_the_generation_are_recorded_as_python_does() -> Result<()> {
    replays(&["mark_shown", "advance"]).await
}

/// Names of the answers `listed`, in the order given.
fn names(listed: &[gobby_comms::model::CommsMessage]) -> Vec<&str> {
    listed
        .iter()
        .map(|answer| answer.content.as_str())
        .collect()
}

#[tokio::test]
async fn pending_answers_and_unshown_statuses_are_listed_oldest_first() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    let recorded = recorded()?;
    let listing = &recorded["listing"];
    // Planted newest first, so insertion order cannot pass for the recorded one.
    let planted: Vec<_> = (0..).zip(array(listing, "planted")?).collect();
    for (age, answer) in planted.into_iter().rev() {
        let name = answer["name"].as_str().context("a listed name")?;
        hub.plant(name, ASKER, &answer["metadata"], age * 60)
            .await?;
    }
    assert_eq!(
        json!(names(&hub.ledger.list_pending_answers().await?)),
        listing["pending"]
    );
    assert_eq!(
        json!(names(&hub.ledger.list_unshown_statuses().await?)),
        listing["unshown"]
    );
    Ok(())
}

#[tokio::test]
async fn another_machines_answers_are_neither_listed_nor_swept() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    let answer = |outcome: &str| json!({"answer_delivery": "responder", "answer_outcome": outcome, "answer_attempt": 1});
    let mut remote = Vec::new();
    for (age, outcome) in (0..).zip(["pending", "failed", "started"]) {
        hub.plant(outcome, ASKER, &answer(outcome), age).await?;
        remote.push((
            hub.plant(outcome, REMOTE_ASKER, &answer(outcome), age)
                .await?,
            answer(outcome),
        ));
    }

    // The machine's own answers are found, one each, so an empty answer cannot pass.
    let pending = hub.ledger.list_pending_answers().await?;
    assert_eq!(names(&pending), ["pending"]);
    let unshown = hub.ledger.list_unshown_statuses().await?;
    assert_eq!(names(&unshown), ["failed"]);
    let swept = hub.ledger.sweep_in_doubt_answers("mine").await?;
    assert_eq!(names(&swept), ["started"]);
    for found in pending.iter().chain(&unshown).chain(&swept) {
        assert_eq!(found.session_id, Some(ASKER), "{}", found.content);
    }
    for (id, metadata) in remote {
        assert_eq!(hub.metadata(id).await?, metadata);
    }

    let elsewhere = HubAnswerLedger::new(hub.db.pool.clone(), OTHER_MACHINE);
    let there = elsewhere.list_pending_answers().await?;
    assert_eq!(names(&there), ["pending"]);
    assert_eq!(there[0].session_id, Some(REMOTE_ASKER));
    Ok(())
}

/// Not Python's behaviour: its claim takes any answer it is given.
#[tokio::test]
async fn another_machines_answer_is_never_claimed() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    let pending =
        json!({"answer_delivery": "responder", "answer_outcome": "pending", "answer_attempt": 1});
    let id = hub.plant("remote", REMOTE_ASKER, &pending, 0).await?;

    assert!(!hub.ledger.claim_answer(id, 1, "mine").await?);
    assert_eq!(hub.metadata(id).await?, pending);
    let (_, closed) = hub.mailbox(id).await?;
    assert!(!closed, "the mailbox row stays open for its own machine");

    let elsewhere = HubAnswerLedger::new(hub.db.pool.clone(), OTHER_MACHINE);
    assert!(elsewhere.claim_answer(id, 1, "theirs").await?);
    Ok(())
}

/// Waits until two backends of this database wait for a lock. The caller's open transaction
/// would otherwise keep showing the activity of its first poll.
async fn both_claims_wait(hub: &Hub) -> Result<()> {
    for _ in 0..500 {
        hub.db
            .client
            .batch_execute("SELECT pg_stat_clear_snapshot()")
            .await?;
        let row = hub
            .db
            .client
            .query_one(
                "SELECT count(*) FROM pg_stat_activity \
                 WHERE datname = current_database() AND wait_event_type = 'Lock'",
                &[],
            )
            .await?;
        if row.try_get::<_, i64>(0)? == 2 {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    bail!("the two claims never waited for the held answer")
}

#[tokio::test]
async fn of_two_concurrent_claims_one_starts_the_turn() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    let pending =
        json!({"answer_delivery": "responder", "answer_outcome": "pending", "answer_attempt": 1});
    let id = hub.plant("raced", ASKER, &pending, 0).await?;

    // Both claims have started before either can read the row.
    hub.db.client.batch_execute("BEGIN").await?;
    hub.db
        .client
        .execute(
            "SELECT 1 FROM comms_messages WHERE id = $1 FOR UPDATE",
            &[&id],
        )
        .await?;
    let claims = ["first", "second"].map(|epoch| {
        let ledger = Arc::clone(&hub.ledger);
        tokio::spawn(async move {
            let won = ledger.claim_answer(id, 1, epoch).await?;
            Ok::<_, StoreError>((epoch, won))
        })
    });
    let waited = both_claims_wait(&hub).await;
    hub.db.client.batch_execute("COMMIT").await?;
    let mut winners = Vec::new();
    for claim in claims {
        let (epoch, won) = claim.await??;
        if won {
            winners.push(epoch);
        }
    }
    assert_eq!(winners.len(), 1, "winners: {winners:?}");
    waited?;
    let stored = hub.metadata(id).await?;
    assert_eq!(stored["answer_epoch"], json!(winners[0]));
    Ok(())
}

#[tokio::test]
async fn an_answer_stays_pending_when_its_mailbox_row_cannot_close() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    let pending =
        json!({"answer_delivery": "responder", "answer_outcome": "pending", "answer_attempt": 1});
    let id = hub.plant("held", ASKER, &pending, 0).await?;
    hub.db
        .client
        .batch_execute(
            "CREATE FUNCTION refuse_close() RETURNS trigger LANGUAGE plpgsql AS \
               $$ BEGIN RAISE EXCEPTION 'mailbox refused'; END $$; \
             CREATE TRIGGER refuse_close BEFORE UPDATE ON inter_session_messages \
               FOR EACH ROW EXECUTE FUNCTION refuse_close();",
        )
        .await?;

    let claimed = hub.ledger.claim_answer(id, 1, "mine").await;
    assert!(claimed.is_err(), "claimed: {claimed:?}");
    let blocked = hub.ledger.block_answer(id, 1).await;
    assert!(blocked.is_err(), "the block must fail too");
    assert_eq!(hub.metadata(id).await?, pending);
    Ok(())
}
