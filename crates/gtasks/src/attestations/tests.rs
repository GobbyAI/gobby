use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, SecondsFormat, Utc};
use gobby_core::session_variables::{SessionVariableMutation, merge_variables_in};
use serde_json::{Map, Value, json};
use tokio::sync::oneshot;
use tokio_postgres::Client;
use tokio_postgres::error::SqlState;
use uuid::Uuid;

use super::author::tests::{
    AUTHOR_SESSION, FixturePolicy, MACHINE, OTHER_SESSION, committed, rolled_back, test_pool,
    with_authors,
};
use super::{
    AttestationRefusal, AttestationRow, append_attestation, attestation_history,
    persist_attestation, record_attestation,
};
use crate::commits::test_support::{CHILD, ROOT, with_database_url};

const MISSING_TASK: &str = "20000000-0000-4000-8000-0000000000ff";

pub(super) fn submission(
    evidence: Value,
    idempotency_key: Option<&str>,
) -> Result<Map<String, Value>> {
    Ok(serde_json::from_value(json!({
        "kind": "evidence-kind",
        "result": "evidence-result",
        "summary": "Appended evidence fixture",
        "evidence": evidence,
        "reference": null,
        "supersedes_id": null,
        "idempotency_key": idempotency_key,
    }))?)
}

pub(super) fn at(instant: &str) -> Result<DateTime<Utc>> {
    Ok(instant.parse()?)
}

pub(super) async fn task_updated_at(client: &Client, task_id: Uuid) -> Result<DateTime<Utc>> {
    Ok(client
        .query_one("SELECT updated_at FROM tasks WHERE id = $1", &[&task_id])
        .await?
        .try_get(0)?)
}

fn attestation() -> Result<AttestationRow<'static>> {
    let id: Uuid = "20000000-0000-4000-8000-000000000099".parse()?;
    let task_id: Uuid = ROOT.parse()?;
    let session_id = "40000000-0000-4000-8000-000000000011";
    let recorded_at: DateTime<Utc> = "2026-02-01T12:00:00Z".parse()?;
    Ok(AttestationRow {
        id,
        task_id,
        session_id,
        recorded_at,
        body: json!({
            "kind": "evidence-kind",
            "result": "evidence-result",
            "summary": "Stored evidence fixture",
            "evidence": {"checked": true},
            "reference": null,
            "supersedes_id": null,
            "idempotency_key": null,
            "id": id.to_string(),
            "task_id": task_id.to_string(),
            "sequence": 1,
            "session_id": session_id,
            "agent_definition": "fixture-author",
            "agent_definition_hash": "fixture-digest",
            "agent_capabilities": [],
            "created_at": recorded_at.to_rfc3339_opts(SecondsFormat::Secs, true),
        }),
    })
}

#[test]
fn attestation_body_matches_python_record_fields() -> Result<()> {
    let mut record = attestation()?;
    let submission: Map<String, Value> = serde_json::from_value(json!({
        "kind": "evidence-kind",
        "result": "evidence-result",
        "summary": "Stored evidence fixture",
        "evidence": {"checked": true},
        "reference": null,
        "supersedes_id": null,
        "idempotency_key": null,
    }))?;
    let expected = record.body.to_string();
    record.prepare_body(submission, 1, "fixture-author", "fixture-digest", &[]);
    assert_eq!(record.body.to_string(), expected);
    Ok(())
}

#[test]
fn attestation_body_preserves_python_microsecond_precision() -> Result<()> {
    let mut record = attestation()?;
    record.recorded_at = "2026-02-01T12:00:00.123Z".parse()?;
    record.prepare_body(
        Map::new(),
        2,
        "fixture-author",
        "fixture-digest",
        &["read".to_owned()],
    );
    assert_eq!(record.body["created_at"], "2026-02-01T12:00:00.123000Z");
    assert_eq!(record.body["sequence"], 2);
    assert_eq!(record.body["agent_capabilities"], json!(["read"]));
    Ok(())
}

#[test]
fn attestation_body_truncates_submicrosecond_instants() -> Result<()> {
    let mut record = attestation()?;
    for (instant, expected) in [
        ("2026-02-01T12:00:00.000000999Z", "2026-02-01T12:00:00Z"),
        (
            "2026-02-01T12:00:00.123456999Z",
            "2026-02-01T12:00:00.123456Z",
        ),
    ] {
        record.recorded_at = instant.parse()?;
        record.prepare_body(Map::new(), 1, "fixture-author", "fixture-digest", &[]);
        assert_eq!(record.body["created_at"], expected);
        // The task timestamp written by persistence must use the same instant.
        assert_eq!(record.recorded_at, expected.parse::<DateTime<Utc>>()?);
    }
    Ok(())
}

#[test]
fn attestation_persistence_commits_evidence_and_task_timestamp() -> Result<()> {
    with_database_url(async |client, url| {
        let pool = test_pool(&url)?;
        let evidence = attestation()?;
        committed(&pool, async |tx| {
            Ok(persist_attestation(tx, &evidence).await?)
        })
        .await?;

        let stored = client
            .query_opt(
                "SELECT task_id, author, author_type, body FROM task_comments WHERE id = $1",
                &[&evidence.id],
            )
            .await?
            .expect("committing the attestation transaction stores the evidence row");
        assert_eq!(stored.try_get::<_, Uuid>("task_id")?, evidence.task_id);
        assert_eq!(stored.try_get::<_, String>("author")?, evidence.session_id);
        assert_eq!(
            stored.try_get::<_, String>("author_type")?,
            "task_attestation"
        );
        let body: String = stored.try_get("body")?;
        assert_eq!(serde_json::from_str::<Value>(&body)?, evidence.body);

        let updated = client
            .query_one(
                "SELECT updated_at FROM tasks WHERE id = $1",
                &[&evidence.task_id],
            )
            .await?;
        assert_eq!(
            updated.try_get::<_, DateTime<Utc>>(0)?,
            evidence.recorded_at
        );
        Ok(())
    })
}

#[test]
fn attestation_persistence_rolls_back_evidence_and_task_timestamp() -> Result<()> {
    with_database_url(async |client, url| {
        let pool = test_pool(&url)?;
        let evidence = attestation()?;
        let task_timestamp = "SELECT updated_at FROM tasks WHERE id = $1";
        let before = rolled_back(&pool, async |tx| {
            let before = tx.query_one(task_timestamp, &[&evidence.task_id]).await?;
            persist_attestation(tx, &evidence).await?;
            let inside = tx.query_one(task_timestamp, &[&evidence.task_id]).await?;
            assert_eq!(inside.try_get::<_, DateTime<Utc>>(0)?, evidence.recorded_at);
            Ok(before)
        })
        .await?;

        let stored = client
            .query_opt(
                "SELECT id FROM task_comments WHERE id = $1",
                &[&evidence.id],
            )
            .await?;
        assert!(stored.is_none());
        let after = client
            .query_one(task_timestamp, &[&evidence.task_id])
            .await?;
        assert_eq!(
            after.try_get::<_, DateTime<Utc>>(0)?,
            before.try_get::<_, DateTime<Utc>>(0)?
        );
        Ok(())
    })
}

#[test]
fn attestation_history_sees_records_in_the_task_transaction() -> Result<()> {
    with_database_url(async |client, url| {
        let pool = test_pool(&url)?;
        let evidence = attestation()?;
        rolled_back(&pool, async move |tx| {
            assert!(attestation_history(tx, ROOT).await?.is_empty());

            persist_attestation(tx, &evidence).await?;
            assert_eq!(attestation_history(tx, ROOT).await?, vec![evidence.body]);
            Ok(())
        })
        .await?;
        assert!(crate::detail::attestations(&client, ROOT).await?.is_empty());
        Ok(())
    })
}

#[test]
fn append_numbers_records_after_the_history() -> Result<()> {
    with_authors(async |client, pool| {
        let task: Uuid = ROOT.parse()?;
        let ((first, first_created), (second, second_created)) = committed(&pool, async |tx| {
            let first = append_attestation(
                tx,
                task,
                AUTHOR_SESSION,
                submission(json!({"checked": true}), None)?,
                at("2026-02-01T12:00:00Z")?,
                &FixturePolicy::default(),
            )
            .await?;
            let second = append_attestation(
                tx,
                task,
                AUTHOR_SESSION,
                submission(json!({"checked": false}), None)?,
                at("2026-02-01T12:00:01Z")?,
                &FixturePolicy::default(),
            )
            .await?;
            Ok((first, second))
        })
        .await?;
        assert_eq!(
            (&first["sequence"], &second["sequence"]),
            (&json!(1), &json!(2))
        );
        assert!(first_created && second_created);
        assert_eq!(
            crate::detail::attestations(&client, ROOT).await?,
            vec![first, second]
        );
        assert_eq!(
            task_updated_at(&client, task).await?,
            at("2026-02-01T12:00:01Z")?
        );
        Ok(())
    })
}

#[test]
fn append_replays_identical_keyed_evidence_without_writing() -> Result<()> {
    with_authors(async |client, pool| {
        let task: Uuid = ROOT.parse()?;
        let (original, _) = committed(&pool, async |tx| {
            Ok(append_attestation(
                tx,
                task,
                AUTHOR_SESSION,
                submission(json!({"checked": true, "count": 1}), Some("replay-key"))?,
                at("2026-02-01T12:00:00Z")?,
                &FixturePolicy::default(),
            )
            .await?)
        })
        .await?;
        let before = task_updated_at(&client, task).await?;

        let (replayed, created) = committed(&pool, async |tx| {
            Ok(append_attestation(
                tx,
                task,
                AUTHOR_SESSION,
                submission(json!({"count": 1, "checked": true}), Some("replay-key"))?,
                at("2026-02-01T13:00:00Z")?,
                &FixturePolicy::default(),
            )
            .await?)
        })
        .await?;
        assert!(!created, "a replay creates nothing");
        assert_eq!(replayed, original, "a replay returns the original record");
        assert_eq!(
            crate::detail::attestations(&client, ROOT).await?,
            vec![original]
        );
        assert_eq!(task_updated_at(&client, task).await?, before);
        Ok(())
    })
}

#[test]
fn append_refuses_a_key_naming_different_evidence() -> Result<()> {
    with_authors(async |client, pool| {
        let task: Uuid = ROOT.parse()?;
        let (original, _) = committed(&pool, async |tx| {
            Ok(append_attestation(
                tx,
                task,
                AUTHOR_SESSION,
                submission(json!({"checked": true}), Some("refusal-key"))?,
                at("2026-02-01T12:00:00Z")?,
                &FixturePolicy::default(),
            )
            .await?)
        })
        .await?;
        let before = task_updated_at(&client, task).await?;

        // JSON types are preserved: `1` is different evidence from `true`.
        let refused = committed(&pool, async |tx| {
            Ok(append_attestation(
                tx,
                task,
                AUTHOR_SESSION,
                submission(json!({"checked": 1}), Some("refusal-key"))?,
                at("2026-02-01T13:00:00Z")?,
                &FixturePolicy::default(),
            )
            .await)
        })
        .await?;
        assert_eq!(
            refused.map_err(|error| error.to_string()),
            Err("idempotency key already names different evidence".to_owned())
        );
        assert_eq!(
            crate::detail::attestations(&client, ROOT).await?,
            vec![original]
        );
        assert_eq!(task_updated_at(&client, task).await?, before);
        Ok(())
    })
}

#[test]
fn append_scopes_idempotency_keys_to_the_author_session() -> Result<()> {
    with_authors(async |client, pool| {
        let task: Uuid = ROOT.parse()?;
        let ((first, _), (second, created)) = committed(&pool, async |tx| {
            let first = append_attestation(
                tx,
                task,
                AUTHOR_SESSION,
                submission(json!({"checked": true}), Some("shared-key"))?,
                at("2026-02-01T12:00:00Z")?,
                &FixturePolicy::default(),
            )
            .await?;
            let second = append_attestation(
                tx,
                task,
                OTHER_SESSION,
                submission(json!({"checked": false}), Some("shared-key"))?,
                at("2026-02-01T12:00:01Z")?,
                &FixturePolicy::default(),
            )
            .await?;
            Ok((first, second))
        })
        .await?;
        assert!(created, "another session's key names its own evidence");
        assert_eq!(
            (&second["sequence"], &second["session_id"]),
            (&json!(2), &json!(OTHER_SESSION))
        );
        assert_eq!(
            crate::detail::attestations(&client, ROOT).await?,
            vec![first, second]
        );
        Ok(())
    })
}

#[test]
fn append_refuses_a_missing_task() -> Result<()> {
    with_authors(async |client, pool| {
        let task: Uuid = MISSING_TASK.parse()?;
        let refused = committed(&pool, async |tx| {
            Ok(append_attestation(
                tx,
                task,
                AUTHOR_SESSION,
                submission(json!({"checked": true}), None)?,
                at("2026-02-01T12:00:00Z")?,
                &FixturePolicy::default(),
            )
            .await)
        })
        .await?;
        assert_eq!(
            refused.map_err(|error| error.to_string()),
            Err("attestation task does not exist".to_owned())
        );
        let written: i64 = client
            .query_one(
                "SELECT count(*) FROM task_comments WHERE task_id = $1",
                &[&task],
            )
            .await?
            .try_get(0)?;
        assert_eq!(written, 0);
        Ok(())
    })
}

#[test]
fn a_failed_claim_handoff_leaves_no_new_evidence_or_task_update() -> Result<()> {
    with_authors(async |client, pool| {
        let task: Uuid = ROOT.parse()?;
        let before = task_updated_at(&client, task).await?;
        let policy = FixturePolicy {
            claim_recipient: Some("fixture-recipient-without-an-active-run"),
            ..FixturePolicy::default()
        };
        let evidence = submission(json!({"checked": true}), Some("fixture-stage"))?;
        let outcome =
            super::record_attestation(&pool, &policy, AUTHOR_SESSION, ROOT, evidence).await;

        assert!(matches!(
            outcome,
            Err(super::AttestationRefusal::Refused(_))
        ));
        assert!(crate::detail::attestations(&client, ROOT).await?.is_empty());
        assert_eq!(task_updated_at(&client, task).await?, before);
        Ok(())
    })
}

struct CleanCheckout;

impl crate::write::claim_transfer::CheckoutProbe for CleanCheckout {
    fn holder_checkout<'a>(
        &'a self,
        _evidence: &'a crate::write::claim_transfer::HolderEvidence,
    ) -> gobby_core::route_family::BoxFut<'a, crate::write::claim_transfer::CheckoutState> {
        Box::pin(async { crate::write::claim_transfer::CheckoutState::Clean })
    }
}

async fn stage_fixture(client: &Client) -> Result<FixturePolicy> {
    client
        .batch_execute(&format!(
            "UPDATE tasks SET claimed_by_session_id = '{AUTHOR_SESSION}' WHERE id = '{ROOT}';
         UPDATE agent_definitions SET definition_json = '
            {{\"name\":\"fixture-author\",\"capabilities\":[\"manage_task_claims\"],
              \"prompts\":{{\"agent\":\"fixture\"}},\"workflows\":{{\"rule_selectors\":{{}}}},
              \"fixture_grants\":[]}}' WHERE name = 'fixture-author';
         INSERT INTO agent_definitions (id, name, definition_json)
         VALUES (gen_random_uuid(), 'fixture-recipient', '{{\"fixture_grants\":[]}}');
         UPDATE session_variables SET variables = '{{\"_agent_type\":\"fixture-recipient\"}}'
         WHERE session_id = '{OTHER_SESSION}';"
        ))
        .await?;
    client
        .execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, task_id,
                                 provider, prompt, status, created_at)
         SELECT $1::text::uuid, machine_id, id, $2::text::uuid, $3::text::uuid,
                'claude', 'Fixture prompt', 'running', now()
         FROM sessions WHERE id = $4::text::uuid",
            &[&ASSIGNED_RUN, &OTHER_SESSION, &ROOT, &AUTHOR_SESSION],
        )
        .await?;
    Ok(FixturePolicy {
        claim_recipient: Some("fixture-recipient"),
        ..FixturePolicy::default()
    })
}

#[test]
fn claim_handoff_moves_once_and_replay_returns_the_original_record() -> Result<()> {
    with_authors(async |client, pool| {
        let policy = stage_fixture(&client).await?;
        let evidence = submission(json!({"checked": true}), Some("stage-once"))?;
        let first = super::record_attestation_with_probe(
            &pool,
            &policy,
            AUTHOR_SESSION,
            ROOT,
            evidence.clone(),
            Some((MACHINE.parse()?, &CleanCheckout)),
        )
        .await
        .map_err(|error| anyhow!("{error:?}"))?;
        assert_eq!(first["created"], true);
        let owner: String = client
            .query_one(
                "SELECT claimed_by_session_id::text FROM tasks WHERE id = $1",
                &[&ROOT.parse::<Uuid>()?],
            )
            .await?
            .get(0);
        assert_eq!(owner, OTHER_SESSION);
        let replay = record_attestation(&pool, &policy, AUTHOR_SESSION, ROOT, evidence)
            .await
            .map_err(|error| anyhow!("{error:?}"))?;
        assert_eq!(replay["created"], false);
        assert_eq!(replay["record"], first["record"]);
        assert_eq!(
            crate::detail::attestations(&client, ROOT).await?,
            [first["record"].clone()]
        );
        Ok(())
    })
}

#[test]
fn competing_claim_handoffs_commit_only_the_winners_evidence() -> Result<()> {
    with_authors(async |client, pool| {
        let policy = stage_fixture(&client).await?;
        let first = submission(json!({"checked": true}), Some("first"))?;
        let second = submission(json!({"checked": true}), Some("second"))?;
        let checkout = Some((
            MACHINE.parse()?,
            &CleanCheckout as &dyn crate::write::claim_transfer::CheckoutProbe,
        ));
        let (a, b) = tokio::join!(
            super::record_attestation_with_probe(
                &pool,
                &policy,
                AUTHOR_SESSION,
                ROOT,
                first,
                checkout
            ),
            super::record_attestation_with_probe(
                &pool,
                &policy,
                AUTHOR_SESSION,
                ROOT,
                second,
                checkout
            ),
        );
        let (winner, loser) = match (a, b) {
            (Ok(record), Err(error)) | (Err(error), Ok(record)) => (record, error),
            outcomes => return Err(anyhow!("expected exactly one handoff: {outcomes:?}")),
        };
        assert!(matches!(loser, AttestationRefusal::Refused(_)));
        assert_eq!(
            crate::detail::attestations(&client, ROOT).await?,
            [winner["record"].clone()]
        );
        Ok(())
    })
}

#[test]
fn claim_handoff_and_session_variable_mutation_make_progress_together() -> Result<()> {
    with_authors(async |client, pool| {
        let policy = stage_fixture(&client).await?;
        let task: Uuid = ROOT.parse()?;
        let recipient: Uuid = OTHER_SESSION.parse()?;
        let machine = MACHINE.parse()?;
        let evidence = submission(json!({"checked": true}), Some("contested-stage"))?;
        let (send_locked, locked) = oneshot::channel();

        let mutation = committed(&pool, async move |tx| {
            tx.acquire_lock(&SessionVariableMutation {
                session_id: recipient,
            })
            .await?;
            send_locked
                .send(())
                .map_err(|()| anyhow!("handoff left before mutation took the advisory lock"))?;
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let row = tx
                        .query_one(
                            "SELECT EXISTS (SELECT FROM pg_locks
                         WHERE locktype = 'advisory' AND NOT granted
                           AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                            &[],
                        )
                        .await?;
                    if row.try_get::<_, bool>(0)? {
                        return Ok::<_, anyhow::Error>(());
                    }
                }
            })
            .await
            .context("handoff must wait on the variable mutation's advisory lock")??;

            let row = tx
                .query_one(
                    "SELECT claimed_by_session_id::text FROM tasks WHERE id = $1",
                    &[&task],
                )
                .await?;
            assert_eq!(row.try_get::<_, String>(0)?, AUTHOR_SESSION);
            assert!(attestation_history(tx, ROOT).await?.is_empty());

            tx.execute("SET LOCAL lock_timeout = '500ms'", &[]).await?;
            let updates = Map::from_iter([("fixture_marker".to_owned(), json!("updated"))]);
            merge_variables_in(tx, recipient, &updates)
                .await
                .context("ordinary variable mutation must proceed while the handoff waits")?;
            Ok(())
        });
        let handoff = async {
            locked
                .await
                .context("the variable mutation's advisory lock")?;
            super::record_attestation_with_probe(
                &pool,
                &policy,
                AUTHOR_SESSION,
                ROOT,
                evidence,
                Some((machine, &CleanCheckout)),
            )
            .await
            .map_err(|error| anyhow!("{error:?}"))
        };
        let (mutated, handed) = tokio::join!(mutation, handoff);
        mutated?;
        let handed = handed?;
        assert_eq!(handed["created"], true);
        assert_eq!(
            crate::detail::attestations(&client, ROOT).await?,
            [handed["record"].clone()]
        );
        let row = client
            .query_one(
                "SELECT claimed_by_session_id, variables ->> 'fixture_marker',
                    (SELECT count(*) FROM task_lifecycle_events
                     WHERE task_id = $1 AND to_state = 'claim:handed_off')
             FROM tasks JOIN session_variables ON session_id = claimed_by_session_id WHERE id = $1",
                &[&task],
            )
            .await?;
        assert_eq!(row.try_get::<_, Uuid>(0)?, recipient);
        assert_eq!(row.try_get::<_, String>(1)?, "updated");
        assert_eq!(row.try_get::<_, i64>(2)?, 1);
        Ok(())
    })
}

#[test]
fn append_serializes_on_the_task_row_lock() -> Result<()> {
    with_authors(async |client, pool| {
        let task: Uuid = ROOT.parse()?;
        // The waiter names its backend first; it appends only once the holder has the lock.
        let (send_pid, waiter_pid) = oneshot::channel::<i32>();
        let (send_locked, locked) = oneshot::channel::<()>();

        let holder = committed(&pool, async move |tx| {
            let (first, _) = append_attestation(
                tx,
                task,
                AUTHOR_SESSION,
                submission(json!({"checked": true}), None)?,
                at("2026-02-01T12:00:00Z")?,
                &FixturePolicy::default(),
            )
            .await?;
            let waiter_pid = waiter_pid.await.context("the waiter's backend pid")?;
            send_locked
                .send(())
                .map_err(|()| anyhow!("the waiter left before the lock was held"))?;
            // The waiter must be blocked by this holder specifically, read from the live
            // lock table on each poll.
            let blocked = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let held: bool = tx
                        .query_one(
                            "SELECT pg_backend_pid() = ANY(pg_blocking_pids($1))",
                            &[&waiter_pid],
                        )
                        .await?
                        .try_get(0)?;
                    if held {
                        return Ok::<_, anyhow::Error>(());
                    }
                }
            })
            .await;
            Ok((first, blocked))
        });
        // One flat result: the append's refusal and the commit's failure alike.
        let concurrent = committed(&pool, async move |tx| {
            let pid: i32 = tx
                .query_one("SELECT pg_backend_pid()", &[])
                .await?
                .try_get(0)?;
            send_pid
                .send(pid)
                .map_err(|_| anyhow!("the holder left before reading the waiter's pid"))?;
            locked.await.context("the holder's task row lock")?;
            Ok(append_attestation(
                tx,
                task,
                OTHER_SESSION,
                submission(json!({"checked": false}), None)?,
                at("2026-02-01T12:00:01Z")?,
                &FixturePolicy::default(),
            )
            .await)
        });
        let (held, joined) = tokio::join!(holder, concurrent);

        let (first, blocked) = held.context("the holding append")?;
        blocked.context("the second append must wait on the holder's task row lock")??;
        let (second, created) = joined
            .and_then(|appended| appended.map_err(anyhow::Error::from))
            .context("the waiting append")?;
        assert!(created);
        assert_eq!(second["sequence"], 2);
        assert_eq!(
            crate::detail::attestations(&client, ROOT).await?,
            vec![first, second]
        );
        Ok(())
    })
}

#[test]
fn append_materializes_omitted_fields_like_the_history() -> Result<()> {
    with_authors(async |client, pool| {
        let task: Uuid = ROOT.parse()?;
        let mut omitted = submission(json!({}), Some("default-key"))?;
        omitted.remove("evidence");
        omitted.remove("reference");
        let (fresh, created) = committed(&pool, async move |tx| {
            Ok(append_attestation(
                tx,
                task,
                AUTHOR_SESSION,
                omitted,
                at("2026-02-01T12:00:00Z")?,
                &FixturePolicy::default(),
            )
            .await?)
        })
        .await?;
        assert!(created);
        assert_eq!(
            crate::detail::attestations(&client, ROOT).await?,
            vec![fresh.clone()],
            "a fresh record is returned as the history stores it"
        );

        // The explicit defaults name the same evidence as the omitted fields.
        let (replayed, created) = committed(&pool, async |tx| {
            Ok(append_attestation(
                tx,
                task,
                AUTHOR_SESSION,
                submission(json!({}), Some("default-key"))?,
                at("2026-02-01T13:00:00Z")?,
                &FixturePolicy::default(),
            )
            .await?)
        })
        .await?;
        assert!(!created, "a replay creates nothing");
        assert_eq!(replayed, fresh);
        Ok(())
    })
}

#[test]
fn append_requests_admission_only_for_fresh_writes() -> Result<()> {
    with_authors(async |_client, pool| {
        let task: Uuid = ROOT.parse()?;
        let policy = FixturePolicy::default();
        let ((original, _), (replayed, replay_created), (_, fresh_created)) =
            committed(&pool, async |tx| {
                let original = append_attestation(
                    tx,
                    task,
                    AUTHOR_SESSION,
                    submission(json!({"checked": true}), Some("admitted-key"))?,
                    at("2026-02-01T12:00:00Z")?,
                    &policy,
                )
                .await?;
                let replayed = append_attestation(
                    tx,
                    task,
                    AUTHOR_SESSION,
                    submission(json!({"checked": true}), Some("admitted-key"))?,
                    at("2026-02-01T12:00:01Z")?,
                    &policy,
                )
                .await?;
                let fresh = append_attestation(
                    tx,
                    task,
                    AUTHOR_SESSION,
                    submission(json!({"checked": false}), None)?,
                    at("2026-02-01T12:00:02Z")?,
                    &policy,
                )
                .await?;
                Ok((original, replayed, fresh))
            })
            .await?;
        assert_eq!(
            policy.requested().len(),
            2,
            "each fresh write requests admission"
        );
        assert_eq!(
            (replayed, replay_created, fresh_created),
            (original, false, true),
            "an equal keyed replay returns the original without admission"
        );
        Ok(())
    })
}

#[test]
fn append_refused_by_admission_writes_nothing() -> Result<()> {
    with_authors(async |client, pool| {
        let task: Uuid = ROOT.parse()?;
        let mut implementation = submission(json!({"checked": true}), None)?;
        implementation.insert("kind".to_owned(), json!("implementation-kind"));
        let (original, _) = committed(&pool, async move |tx| {
            Ok(append_attestation(
                tx,
                task,
                AUTHOR_SESSION,
                implementation,
                at("2026-02-01T12:00:00Z")?,
                &FixturePolicy::default(),
            )
            .await?)
        })
        .await?;
        let before = task_updated_at(&client, task).await?;

        let mut review = submission(json!({"checked": false}), None)?;
        review.insert("kind".to_owned(), json!("review-kind"));
        let declaring = FixturePolicy {
            declares: true,
            ..FixturePolicy::default()
        };
        // The locked history shows this session implemented, so its review is refused.
        let refused = committed(&pool, async move |tx| {
            Ok(append_attestation(
                tx,
                task,
                AUTHOR_SESSION,
                review,
                at("2026-02-01T13:00:00Z")?,
                &declaring,
            )
            .await)
        })
        .await?;
        assert_eq!(
            refused.map_err(|error| error.to_string()),
            Err(
                "synthetic-closure rule: this session recorded 'implementation-kind' on \
                 this task, so it cannot record review 'review-kind'. Route the review to \
                 an independent seat."
                    .to_owned()
            )
        );
        assert_eq!(
            crate::detail::attestations(&client, ROOT).await?,
            vec![original]
        );
        assert_eq!(task_updated_at(&client, task).await?, before);
        Ok(())
    })
}

/// The author's run on `ROOT`, and a newer run another session owns on `CHILD`.
const ASSIGNED_RUN: &str = "70000000-0000-4000-8000-000000000001";
const NEWER_RUN: &str = "70000000-0000-4000-8000-000000000002";

fn run(id: &str, child: &str, task: &str, status: &str, created_at: &str) -> String {
    format!(
        "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, task_id,
                                 provider, prompt, status, created_at)
         SELECT '{id}', machine_id, '{OTHER_SESSION}', '{child}', '{task}', 'claude',
                'Fixture prompt', '{status}', {created_at}
         FROM sessions WHERE id = '{AUTHOR_SESSION}'"
    )
}

/// Appends assigned-only evidence by the author, then runs `write` from another connection
/// before the append commits. The append decided on the author's assignment, so the write must
/// wait for it.
#[test]
fn assigned_append_fences_pending_and_reassigned_runs() -> Result<()> {
    with_authors(async |client, pool| {
        let task: Uuid = ROOT.parse()?;
        client
            .batch_execute(&format!(
                "{}; {}",
                run(
                    ASSIGNED_RUN,
                    AUTHOR_SESSION,
                    ROOT,
                    "running",
                    "now() - interval '1 minute'"
                ),
                run(NEWER_RUN, OTHER_SESSION, CHILD, "running", "now()"),
            ))
            .await?;
        let policy = FixturePolicy {
            scope: json!({"assigned_only": true}),
            ..FixturePolicy::default()
        };
        client.batch_execute("SET lock_timeout = '300ms'").await?;
        let writes = [
            format!(
                "UPDATE agent_runs SET child_session_id = '{AUTHOR_SESSION}' WHERE id = '{NEWER_RUN}'"
            ),
            run(
                "70000000-0000-4000-8000-000000000003",
                AUTHOR_SESSION,
                CHILD,
                "pending",
                "now()",
            ),
        ];
        for (index, write) in writes.iter().enumerate() {
            let attempt = committed(&pool, async |tx| {
                append_attestation(
                    tx,
                    task,
                    AUTHOR_SESSION,
                    submission(json!({"checked": true}), None)?,
                    at("2026-02-01T12:00:00Z")?,
                    &policy,
                )
                .await?;
                Ok(client.batch_execute(write).await)
            })
            .await?;
            let code = attempt.as_ref().err().and_then(tokio_postgres::Error::code);
            assert_eq!(
                code,
                Some(&SqlState::LOCK_NOT_AVAILABLE),
                "the run write must wait for the append: {write}: {attempt:?}"
            );
            assert_eq!(
                crate::detail::attestations(&client, ROOT).await?.len(),
                index + 1
            );
        }
        Ok(())
    })
}

/// Python's `str.strip` drops the information separators U+001C to U+001F, which are not
/// Unicode white space.
#[test]
fn a_separator_only_summary_is_refused() -> Result<()> {
    with_authors(async |client, pool| {
        let mut fields = submission(json!({"checked": true}), None)?;
        fields.insert("summary".to_owned(), json!("\u{1c}\u{1d}\u{1e}\u{1f}"));
        let refused = record_attestation(
            &pool,
            &FixturePolicy::default(),
            AUTHOR_SESSION,
            ROOT,
            fields,
        )
        .await;
        assert!(
            matches!(
                &refused,
                Err(AttestationRefusal::Refused(text))
                    if text == "kind, result and summary require non-whitespace content"
            ),
            "{refused:?}"
        );
        assert!(crate::detail::attestations(&client, ROOT).await?.is_empty());
        Ok(())
    })
}
