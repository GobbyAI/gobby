//! Storage for task evidence. Admission and tool registration are separate from persistence.

use chrono::{DateTime, SubsecRound, Utc};
use serde_json::{Map, Value, json};
use tokio_postgres::Transaction;
use uuid::Uuid;

struct AttestationRow<'a> {
    id: Uuid,
    task_id: Uuid,
    session_id: &'a str,
    body: Value,
    recorded_at: DateTime<Utc>,
}

impl AttestationRow<'_> {
    /// Append the storage metadata to the already validated submission fields.
    fn prepare_body(
        &mut self,
        mut submission: Map<String, Value>,
        sequence: i64,
        agent_definition: &str,
        agent_definition_hash: &str,
        agent_capabilities: &[String],
    ) {
        self.recorded_at = self.recorded_at.trunc_subsecs(6);
        let created_at = crate::model::isoformat(self.recorded_at).replace("+00:00", "Z");
        submission.extend([
            ("id".to_owned(), json!(self.id.to_string())),
            ("task_id".to_owned(), json!(self.task_id.to_string())),
            ("sequence".to_owned(), json!(sequence)),
            ("session_id".to_owned(), json!(self.session_id)),
            ("agent_definition".to_owned(), json!(agent_definition)),
            (
                "agent_definition_hash".to_owned(),
                json!(agent_definition_hash),
            ),
            ("agent_capabilities".to_owned(), json!(agent_capabilities)),
            ("created_at".to_owned(), json!(created_at)),
        ]);
        self.body = Value::Object(submission);
    }
}

/// Persist the prepared record in the caller's task transaction.
async fn persist_attestation(
    tx: &Transaction<'_>,
    row: &AttestationRow<'_>,
) -> Result<(), tokio_postgres::Error> {
    let body = row.body.to_string();
    tx.execute(
        "INSERT INTO task_comments (id, task_id, author, author_type, body)
         VALUES ($1, $2, $3, 'task_attestation', $4)",
        &[&row.id, &row.task_id, &row.session_id, &body],
    )
    .await?;
    tx.execute(
        "UPDATE tasks SET updated_at = $1 WHERE id = $2",
        &[&row.recorded_at, &row.task_id],
    )
    .await?;
    Ok(())
}

async fn attestation_history(
    tx: &Transaction<'_>,
    task_id: &str,
) -> Result<Vec<Value>, crate::detail::ReadError> {
    crate::detail::attestations_in(tx, task_id).await
}

/// The session and installed definition an appended record is attributed to.
struct Author<'a> {
    session_id: &'a str,
    definition: &'a str,
    definition_hash: &'a str,
    capabilities: &'a [String],
}

/// Why an append wrote nothing.
#[derive(Debug)]
enum AppendError {
    /// Test-only seam until the append lands.
    Unimplemented,
}

impl std::fmt::Display for AppendError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unimplemented => formatter.write_str("attestation append is not implemented"),
        }
    }
}

impl std::error::Error for AppendError {}

/// Append `submission` to `task_id`'s evidence in the caller's transaction, holding the task
/// row lock across the history read, the keyed replay decision, sequence assignment and the
/// insert. Returns the stored record and whether this call created it.
async fn append_attestation(
    tx: &Transaction<'_>,
    task_id: Uuid,
    author: &Author<'_>,
    submission: Map<String, Value>,
    recorded_at: DateTime<Utc>,
) -> Result<(Value, bool), AppendError> {
    let Author {
        session_id,
        definition,
        definition_hash,
        capabilities,
    } = author;
    let _ = (
        tx,
        task_id,
        session_id,
        definition,
        definition_hash,
        capabilities,
        submission,
        recorded_at,
    );
    Err(AppendError::Unimplemented)
}

mod tests {
    use std::time::Duration;

    use anyhow::{Context, Result};
    use chrono::{DateTime, SecondsFormat, Utc};
    use serde_json::{Map, Value, json};
    use tokio_postgres::{Client, NoTls};
    use uuid::Uuid;

    use super::{
        AttestationRow, Author, append_attestation, attestation_history, persist_attestation,
    };
    use crate::commits::test_support::{ROOT, with_database, with_database_url};

    const AUTHOR_SESSION: &str = "40000000-0000-4000-8000-000000000011";
    const OTHER_SESSION: &str = "40000000-0000-4000-8000-000000000012";
    const MISSING_TASK: &str = "20000000-0000-4000-8000-0000000000ff";

    fn author(session_id: &'static str) -> Author<'static> {
        Author {
            session_id,
            definition: "fixture-author",
            definition_hash: "fixture-digest",
            capabilities: &[],
        }
    }

    fn submission(evidence: Value, idempotency_key: Option<&str>) -> Result<Map<String, Value>> {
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

    fn at(instant: &str) -> Result<DateTime<Utc>> {
        Ok(instant.parse()?)
    }

    async fn task_updated_at(client: &Client, task_id: Uuid) -> Result<DateTime<Utc>> {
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
        with_database(async |mut client| {
            let evidence = attestation()?;
            let tx = client.transaction().await?;
            persist_attestation(&tx, &evidence).await?;
            tx.commit().await?;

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
        with_database(async |mut client| {
            let evidence = attestation()?;
            let tx = client.transaction().await?;
            let task_timestamp = "SELECT updated_at FROM tasks WHERE id = $1";
            let before = tx.query_one(task_timestamp, &[&evidence.task_id]).await?;
            persist_attestation(&tx, &evidence).await?;
            let inside = tx.query_one(task_timestamp, &[&evidence.task_id]).await?;
            assert_eq!(inside.try_get::<_, DateTime<Utc>>(0)?, evidence.recorded_at);
            tx.rollback().await?;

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
        with_database(async |mut client| {
            let evidence = attestation()?;
            let tx = client.transaction().await?;
            assert!(attestation_history(&tx, ROOT).await?.is_empty());

            persist_attestation(&tx, &evidence).await?;
            assert_eq!(attestation_history(&tx, ROOT).await?, vec![evidence.body]);

            tx.rollback().await?;
            assert!(crate::detail::attestations(&client, ROOT).await?.is_empty());
            Ok(())
        })
    }

    #[test]
    fn append_numbers_records_after_the_history() -> Result<()> {
        with_database(async |mut client| {
            let task: Uuid = ROOT.parse()?;
            let tx = client.transaction().await?;
            let (first, first_created) = append_attestation(
                &tx,
                task,
                &author(AUTHOR_SESSION),
                submission(json!({"checked": true}), None)?,
                at("2026-02-01T12:00:00Z")?,
            )
            .await?;
            let (second, second_created) = append_attestation(
                &tx,
                task,
                &author(AUTHOR_SESSION),
                submission(json!({"checked": false}), None)?,
                at("2026-02-01T12:00:01Z")?,
            )
            .await?;
            tx.commit().await?;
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
        with_database(async |mut client| {
            let task: Uuid = ROOT.parse()?;
            let tx = client.transaction().await?;
            let (original, _) = append_attestation(
                &tx,
                task,
                &author(AUTHOR_SESSION),
                submission(json!({"checked": true, "count": 1}), Some("replay-key"))?,
                at("2026-02-01T12:00:00Z")?,
            )
            .await?;
            tx.commit().await?;
            let before = task_updated_at(&client, task).await?;

            let tx = client.transaction().await?;
            let (replayed, created) = append_attestation(
                &tx,
                task,
                &author(AUTHOR_SESSION),
                submission(json!({"count": 1, "checked": true}), Some("replay-key"))?,
                at("2026-02-01T13:00:00Z")?,
            )
            .await?;
            tx.commit().await?;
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
        with_database(async |mut client| {
            let task: Uuid = ROOT.parse()?;
            let tx = client.transaction().await?;
            let (original, _) = append_attestation(
                &tx,
                task,
                &author(AUTHOR_SESSION),
                submission(json!({"checked": true}), Some("refusal-key"))?,
                at("2026-02-01T12:00:00Z")?,
            )
            .await?;
            tx.commit().await?;
            let before = task_updated_at(&client, task).await?;

            let tx = client.transaction().await?;
            // JSON types are preserved: `1` is different evidence from `true`.
            let refused = append_attestation(
                &tx,
                task,
                &author(AUTHOR_SESSION),
                submission(json!({"checked": 1}), Some("refusal-key"))?,
                at("2026-02-01T13:00:00Z")?,
            )
            .await;
            tx.commit().await?;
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
        with_database(async |mut client| {
            let task: Uuid = ROOT.parse()?;
            let tx = client.transaction().await?;
            let (first, _) = append_attestation(
                &tx,
                task,
                &author(AUTHOR_SESSION),
                submission(json!({"checked": true}), Some("shared-key"))?,
                at("2026-02-01T12:00:00Z")?,
            )
            .await?;
            let (second, created) = append_attestation(
                &tx,
                task,
                &author(OTHER_SESSION),
                submission(json!({"checked": false}), Some("shared-key"))?,
                at("2026-02-01T12:00:01Z")?,
            )
            .await?;
            tx.commit().await?;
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
        with_database(async |mut client| {
            let task: Uuid = MISSING_TASK.parse()?;
            let tx = client.transaction().await?;
            let refused = append_attestation(
                &tx,
                task,
                &author(AUTHOR_SESSION),
                submission(json!({"checked": true}), None)?,
                at("2026-02-01T12:00:00Z")?,
            )
            .await;
            tx.commit().await?;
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
    fn append_serializes_on_the_task_row_lock() -> Result<()> {
        with_database_url(async |mut client, url| {
            let task: Uuid = ROOT.parse()?;
            let (waiter, connection) = tokio_postgres::connect(&url, NoTls).await?;
            let connection = tokio::spawn(connection);
            let waiter_pid: i32 = waiter
                .query_one("SELECT pg_backend_pid()", &[])
                .await?
                .try_get(0)?;

            let tx = client.transaction().await?;
            let (first, _) = append_attestation(
                &tx,
                task,
                &author(AUTHOR_SESSION),
                submission(json!({"checked": true}), None)?,
                at("2026-02-01T12:00:00Z")?,
            )
            .await?;
            let concurrent = tokio::spawn(async move {
                let mut waiter = waiter;
                let tx = waiter.transaction().await?;
                let appended = append_attestation(
                    &tx,
                    task,
                    &author(OTHER_SESSION),
                    submission(json!({"checked": false}), None)?,
                    at("2026-02-01T12:00:01Z")?,
                )
                .await;
                // One flat result: the append's refusal and the commit's failure alike.
                let appended = appended.map_err(anyhow::Error::from);
                let committed = tx.commit().await.map_err(anyhow::Error::from);
                appended.and_then(|record| committed.map(|()| record))
            });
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
                        return Ok::<_, tokio_postgres::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            tx.commit().await?;
            let joined = concurrent.await;
            let closed = connection.await;

            blocked.context("the second append must wait on the holder's task row lock")??;
            let (second, created) = joined
                .context("join the waiting append")?
                .context("the waiting append")?;
            closed.context("join the waiter connection")??;
            assert!(created);
            assert_eq!(second["sequence"], 2);
            assert_eq!(
                crate::detail::attestations(&client, ROOT).await?,
                vec![first, second]
            );
            Ok(())
        })
    }
}
