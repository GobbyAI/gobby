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

mod tests {
    use anyhow::Result;
    use chrono::{DateTime, SecondsFormat, Utc};
    use serde_json::{Map, Value, json};
    use uuid::Uuid;

    use super::{AttestationRow, attestation_history, persist_attestation};
    use crate::commits::test_support::{ROOT, with_database};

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
}
