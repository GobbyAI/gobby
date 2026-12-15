//! Storage for task evidence. Admission and tool registration are separate from persistence.

use chrono::{DateTime, SubsecRound, Utc};
use serde_json::{Map, Value, json};
use tokio_postgres::Transaction;
use uuid::Uuid;

mod admission;
mod author;

use crate::admission::AdmissionPolicy;
use author::{admit_fresh, resolve_author};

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

/// Why an append wrote nothing.
#[derive(Debug)]
enum AppendError {
    MissingTask,
    DifferentEvidence,
    Refused(String),
    /// The definition model could not evaluate the author's definition or a rule it selects.
    Policy(String),
    History(crate::detail::ReadError),
    Database(tokio_postgres::Error),
}

impl std::fmt::Display for AppendError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingTask => formatter.write_str("attestation task does not exist"),
            Self::DifferentEvidence => {
                formatter.write_str("idempotency key already names different evidence")
            }
            Self::Refused(text) => formatter.write_str(text),
            Self::Policy(text) => {
                write!(
                    formatter,
                    "attestation admission could not be evaluated: {text}"
                )
            }
            Self::History(error) => error.fmt(formatter),
            Self::Database(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for AppendError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::MissingTask | Self::DifferentEvidence | Self::Refused(_) | Self::Policy(_) => {
                None
            }
            Self::History(error) => Some(error),
            Self::Database(error) => Some(error),
        }
    }
}

impl From<crate::detail::ReadError> for AppendError {
    fn from(error: crate::detail::ReadError) -> Self {
        Self::History(error)
    }
}

impl From<tokio_postgres::Error> for AppendError {
    fn from(error: tokio_postgres::Error) -> Self {
        Self::Database(error)
    }
}

/// The submission fields, with the defaults a stored record carries.
fn submission_fields() -> [(&'static str, Value); 7] {
    [
        ("kind", Value::Null),
        ("result", Value::Null),
        ("summary", Value::Null),
        ("evidence", json!({})),
        ("reference", Value::Null),
        ("supersedes_id", Value::Null),
        ("idempotency_key", Value::Null),
    ]
}

/// The submission as the history materializes it, so comparison, insertion and the returned
/// record share one representation.
fn canonical_submission(mut submission: Map<String, Value>) -> Map<String, Value> {
    for (key, default) in submission_fields() {
        submission.entry(key).or_insert(default);
    }
    submission
}

/// The submission fields a keyed replay compares.
fn submitted_content(record: &Map<String, Value>) -> [Value; 7] {
    submission_fields().map(|(key, default)| record.get(key).cloned().unwrap_or(default))
}

/// Append `submission` to `task_id`'s evidence in the caller's transaction, holding the task
/// row lock across author resolution, the history read, the keyed replay decision, admission,
/// sequence assignment and the insert. `session_id` must resolve to a registered session in
/// the task's project with an enabled, valid definition before a key can replay; `policy`
/// judges only a fresh write, against the locked history. Returns the stored record and
/// whether this call created it.
async fn append_attestation(
    tx: &Transaction<'_>,
    task_id: Uuid,
    session_id: &str,
    submission: Map<String, Value>,
    recorded_at: DateTime<Utc>,
    policy: &dyn AdmissionPolicy,
) -> Result<(Value, bool), AppendError> {
    let project_id: Uuid = tx
        .query_opt(
            "SELECT project_id FROM tasks WHERE id = $1 FOR UPDATE",
            &[&task_id],
        )
        .await?
        .ok_or(AppendError::MissingTask)?
        .try_get(0)?;
    let author = resolve_author(tx, project_id, session_id, policy).await?;
    let submission = canonical_submission(submission);
    let history = attestation_history(tx, &task_id.to_string()).await?;
    if let Some(key) = submission
        .get("idempotency_key")
        .filter(|key| !key.is_null())
    {
        let keyed = history.iter().find(|record| {
            record["session_id"] == author.session_id && &record["idempotency_key"] == key
        });
        if let Some(original) = keyed {
            // Value equality keeps JSON types (`1` is not `true`) and ignores object key order.
            let same = original
                .as_object()
                .is_some_and(|stored| submitted_content(stored) == submitted_content(&submission));
            return if same {
                Ok((original.clone(), false))
            } else {
                Err(AppendError::DifferentEvidence)
            };
        }
    }
    admit_fresh(tx, project_id, &author, &submission, &history, policy).await?;
    let sequence = history
        .last()
        .and_then(|record| record["sequence"].as_i64())
        .map_or(1, |last| last + 1);
    let mut row = AttestationRow {
        id: Uuid::new_v4(),
        task_id,
        session_id: &author.session_id,
        body: Value::Null,
        recorded_at,
    };
    row.prepare_body(
        submission,
        sequence,
        &author.definition,
        &author.definition_hash,
        &author.capabilities,
    );
    persist_attestation(tx, &row).await?;
    Ok((row.body, true))
}

mod tests {
    use std::time::Duration;

    use anyhow::{Context, Result};
    use chrono::{DateTime, SecondsFormat, Utc};
    use serde_json::{Map, Value, json};
    use tokio_postgres::{Client, NoTls};
    use uuid::Uuid;

    use super::author::tests::{
        AUTHOR_SESSION, FixturePolicy, OTHER_SESSION, with_authors, with_authors_url,
    };
    use super::{AttestationRow, append_attestation, attestation_history, persist_attestation};
    use crate::commits::test_support::{ROOT, with_database};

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
        with_authors(async |mut client| {
            let task: Uuid = ROOT.parse()?;
            let tx = client.transaction().await?;
            let (first, first_created) = append_attestation(
                &tx,
                task,
                AUTHOR_SESSION,
                submission(json!({"checked": true}), None)?,
                at("2026-02-01T12:00:00Z")?,
                &FixturePolicy::default(),
            )
            .await?;
            let (second, second_created) = append_attestation(
                &tx,
                task,
                AUTHOR_SESSION,
                submission(json!({"checked": false}), None)?,
                at("2026-02-01T12:00:01Z")?,
                &FixturePolicy::default(),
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
        with_authors(async |mut client| {
            let task: Uuid = ROOT.parse()?;
            let tx = client.transaction().await?;
            let (original, _) = append_attestation(
                &tx,
                task,
                AUTHOR_SESSION,
                submission(json!({"checked": true, "count": 1}), Some("replay-key"))?,
                at("2026-02-01T12:00:00Z")?,
                &FixturePolicy::default(),
            )
            .await?;
            tx.commit().await?;
            let before = task_updated_at(&client, task).await?;

            let tx = client.transaction().await?;
            let (replayed, created) = append_attestation(
                &tx,
                task,
                AUTHOR_SESSION,
                submission(json!({"count": 1, "checked": true}), Some("replay-key"))?,
                at("2026-02-01T13:00:00Z")?,
                &FixturePolicy::default(),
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
        with_authors(async |mut client| {
            let task: Uuid = ROOT.parse()?;
            let tx = client.transaction().await?;
            let (original, _) = append_attestation(
                &tx,
                task,
                AUTHOR_SESSION,
                submission(json!({"checked": true}), Some("refusal-key"))?,
                at("2026-02-01T12:00:00Z")?,
                &FixturePolicy::default(),
            )
            .await?;
            tx.commit().await?;
            let before = task_updated_at(&client, task).await?;

            let tx = client.transaction().await?;
            // JSON types are preserved: `1` is different evidence from `true`.
            let refused = append_attestation(
                &tx,
                task,
                AUTHOR_SESSION,
                submission(json!({"checked": 1}), Some("refusal-key"))?,
                at("2026-02-01T13:00:00Z")?,
                &FixturePolicy::default(),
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
        with_authors(async |mut client| {
            let task: Uuid = ROOT.parse()?;
            let tx = client.transaction().await?;
            let (first, _) = append_attestation(
                &tx,
                task,
                AUTHOR_SESSION,
                submission(json!({"checked": true}), Some("shared-key"))?,
                at("2026-02-01T12:00:00Z")?,
                &FixturePolicy::default(),
            )
            .await?;
            let (second, created) = append_attestation(
                &tx,
                task,
                OTHER_SESSION,
                submission(json!({"checked": false}), Some("shared-key"))?,
                at("2026-02-01T12:00:01Z")?,
                &FixturePolicy::default(),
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
        with_authors(async |mut client| {
            let task: Uuid = MISSING_TASK.parse()?;
            let tx = client.transaction().await?;
            let refused = append_attestation(
                &tx,
                task,
                AUTHOR_SESSION,
                submission(json!({"checked": true}), None)?,
                at("2026-02-01T12:00:00Z")?,
                &FixturePolicy::default(),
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
        with_authors_url(async |mut client, url| {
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
                AUTHOR_SESSION,
                submission(json!({"checked": true}), None)?,
                at("2026-02-01T12:00:00Z")?,
                &FixturePolicy::default(),
            )
            .await?;
            let concurrent = tokio::spawn(async move {
                let mut waiter = waiter;
                let tx = waiter.transaction().await?;
                let appended = append_attestation(
                    &tx,
                    task,
                    OTHER_SESSION,
                    submission(json!({"checked": false}), None)?,
                    at("2026-02-01T12:00:01Z")?,
                    &FixturePolicy::default(),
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

    #[test]
    fn append_materializes_omitted_fields_like_the_history() -> Result<()> {
        with_authors(async |mut client| {
            let task: Uuid = ROOT.parse()?;
            let mut omitted = submission(json!({}), Some("default-key"))?;
            omitted.remove("evidence");
            omitted.remove("reference");
            let tx = client.transaction().await?;
            let (fresh, created) = append_attestation(
                &tx,
                task,
                AUTHOR_SESSION,
                omitted,
                at("2026-02-01T12:00:00Z")?,
                &FixturePolicy::default(),
            )
            .await?;
            tx.commit().await?;
            assert!(created);
            assert_eq!(
                crate::detail::attestations(&client, ROOT).await?,
                vec![fresh.clone()],
                "a fresh record is returned as the history stores it"
            );

            let tx = client.transaction().await?;
            // The explicit defaults name the same evidence as the omitted fields.
            let (replayed, created) = append_attestation(
                &tx,
                task,
                AUTHOR_SESSION,
                submission(json!({}), Some("default-key"))?,
                at("2026-02-01T13:00:00Z")?,
                &FixturePolicy::default(),
            )
            .await?;
            tx.commit().await?;
            assert!(!created, "a replay creates nothing");
            assert_eq!(replayed, fresh);
            Ok(())
        })
    }

    #[test]
    fn append_requests_admission_only_for_fresh_writes() -> Result<()> {
        with_authors(async |mut client| {
            let task: Uuid = ROOT.parse()?;
            let policy = FixturePolicy::default();
            let tx = client.transaction().await?;
            let (original, _) = append_attestation(
                &tx,
                task,
                AUTHOR_SESSION,
                submission(json!({"checked": true}), Some("admitted-key"))?,
                at("2026-02-01T12:00:00Z")?,
                &policy,
            )
            .await?;
            let (replayed, replay_created) = append_attestation(
                &tx,
                task,
                AUTHOR_SESSION,
                submission(json!({"checked": true}), Some("admitted-key"))?,
                at("2026-02-01T12:00:01Z")?,
                &policy,
            )
            .await?;
            let (_, fresh_created) = append_attestation(
                &tx,
                task,
                AUTHOR_SESSION,
                submission(json!({"checked": false}), None)?,
                at("2026-02-01T12:00:02Z")?,
                &policy,
            )
            .await?;
            tx.commit().await?;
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
        with_authors(async |mut client| {
            let task: Uuid = ROOT.parse()?;
            let mut implementation = submission(json!({"checked": true}), None)?;
            implementation.insert("kind".to_owned(), json!("implementation-kind"));
            let tx = client.transaction().await?;
            let (original, _) = append_attestation(
                &tx,
                task,
                AUTHOR_SESSION,
                implementation,
                at("2026-02-01T12:00:00Z")?,
                &FixturePolicy::default(),
            )
            .await?;
            tx.commit().await?;
            let before = task_updated_at(&client, task).await?;

            let mut review = submission(json!({"checked": false}), None)?;
            review.insert("kind".to_owned(), json!("review-kind"));
            let declaring = FixturePolicy {
                declares: true,
                ..FixturePolicy::default()
            };
            let tx = client.transaction().await?;
            // The locked history shows this session implemented, so its review is refused.
            let refused = append_attestation(
                &tx,
                task,
                AUTHOR_SESSION,
                review,
                at("2026-02-01T13:00:00Z")?,
                &declaring,
            )
            .await;
            tx.commit().await?;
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
}
