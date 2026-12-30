use std::path::Path;
use std::time::SystemTime;

use anyhow::{Context, Result, ensure};
use gobby_comms::inbound::files::AdmittedFile;
use gobby_core::json::quote;
use gobby_core::postgres_pool::Pool;
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[derive(Clone)]
pub(super) struct ReportStore {
    pub pool: std::sync::Arc<Pool>,
    pub project: Uuid,
    pub machine: Uuid,
    pub destination: String,
}

pub(super) struct Baseline {
    pub snapshot: Value,
    pub created_at: SystemTime,
}

pub(super) struct CapturedReport {
    pub bytes: Vec<u8>,
    pub record: Option<RecordedArtifact>,
}

pub(super) struct RecordedArtifact {
    id: i64,
    digest: String,
}

pub(super) fn destination_key(channel: &str, destination: &str) -> String {
    format!("[{}, {}]", quote(channel, true), quote(destination, true))
}

pub(super) fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

impl ReportStore {
    pub async fn baseline(&self) -> Result<Option<Baseline>> {
        let db = self.pool.get().await?;
        let Some(row) = db
            .query_opt(
                "SELECT snapshot, created_at FROM status_report_runs
             WHERE project_id = $1 AND machine_id = $2 AND destination_key = $3
             AND mode = 'full' AND delivered_at IS NOT NULL ORDER BY id DESC LIMIT 1",
                &[&self.project, &self.machine, &self.destination],
            )
            .await?
        else {
            return Ok(None);
        };
        let snapshot: Value = row.try_get(0)?;
        let snapshot = match snapshot {
            Value::String(text) => serde_json::from_str(&text)?,
            value => value,
        };
        ensure!(
            snapshot
                .as_object()
                .is_some_and(|sections| sections.values().all(|section| {
                    section
                        .as_object()
                        .is_some_and(|rows| rows.values().all(Value::is_string))
                })),
            "Delivered report baseline is malformed"
        );
        Ok(Some(Baseline {
            snapshot,
            created_at: row.try_get(1)?,
        }))
    }

    pub async fn reserve(&self, mode: &str, created_at: SystemTime) -> Result<i64> {
        self.pool.transaction(None, async |tx| {
            let row = tx.query_one(
                "INSERT INTO status_report_runs (project_id, machine_id, destination_key, mode, created_at)
                 VALUES ($1, $2, $3, $4, $5) RETURNING id",
                &[&self.project, &self.machine, &self.destination, &mode, &created_at],
            ).await?;
            Ok(row.try_get(0)?)
        }).await
    }

    pub async fn publish(
        &self,
        id: i64,
        path: &Path,
        digest: &str,
        snapshot: &Value,
    ) -> Result<()> {
        let path = path.to_str().context("report path is not UTF-8")?;
        let sql =
            "UPDATE status_report_runs SET file_path = $1, artifact_digest = $2, snapshot = $3
                   WHERE id = $4 AND project_id = $5 AND machine_id = $6 AND destination_key = $7
                   AND file_path IS NULL";
        self.pool
            .transaction(None, async |tx| {
                let updated = tx
                    .execute(
                        sql,
                        &[
                            &path,
                            &digest,
                            &snapshot,
                            &id,
                            &self.project,
                            &self.machine,
                            &self.destination,
                        ],
                    )
                    .await?;
                ensure!(
                    updated == 1,
                    "report publication did not update its reservation"
                );
                Ok(())
            })
            .await
    }

    pub async fn capture(
        &self,
        reports: &Path,
        path: &Path,
        max_bytes: u64,
    ) -> Result<CapturedReport> {
        ensure!(
            path.is_absolute() && path.starts_with(reports) && path != reports,
            "invalid report path"
        );
        let file_path = path.to_str().context("report path is not UTF-8")?;
        let path = path.to_owned();
        // Walk from the filesystem root so that components before `.gobby/reports`
        // also have to pass the same descriptor-relative no-follow checks.
        let bytes = tokio::task::spawn_blocking(move || {
            AdmittedFile::open(Path::new("/"), &path)?.read_named(&path, max_bytes)
        })
        .await??;
        let db = self.pool.get().await?;
        let row = db
            .query_opt(
                "SELECT id, project_id, machine_id, destination_key, artifact_digest
             FROM status_report_runs WHERE file_path = $1",
                &[&file_path],
            )
            .await?;
        let record = if let Some(row) = row {
            let actual = digest(&bytes);
            ensure!(
                row.try_get::<_, Uuid>(1)? == self.project
                    && row.try_get::<_, Uuid>(2)? == self.machine
                    && row.try_get::<_, String>(3)? == self.destination
                    && row.try_get::<_, Option<String>>(4)?.as_deref() == Some(actual.as_str()),
                "report artifact differs from its recorded scope or digest"
            );
            Some(RecordedArtifact {
                id: row.try_get(0)?,
                digest: actual,
            })
        } else {
            None
        };
        Ok(CapturedReport { bytes, record })
    }

    pub async fn acknowledge(&self, record: &RecordedArtifact, message: Uuid) -> Result<()> {
        let sql = "UPDATE status_report_runs SET delivered_at = COALESCE(delivered_at, now()),
                   message_id = COALESCE(message_id, $1)
                   WHERE id = $2 AND project_id = $3 AND machine_id = $4
                   AND destination_key = $5 AND artifact_digest = $6";
        self.pool
            .transaction(None, async |tx| {
                let updated = tx
                    .execute(
                        sql,
                        &[
                            &message,
                            &record.id,
                            &self.project,
                            &self.machine,
                            &self.destination,
                            &record.digest,
                        ],
                    )
                    .await?;
                ensure!(
                    updated == 1,
                    "report acknowledgement did not update its artifact"
                );
                Ok(())
            })
            .await
    }
}
