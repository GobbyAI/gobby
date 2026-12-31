//! JSONL snapshot and restore over an already resolved, trusted file and project.

mod file;
mod format;
mod path;
mod restore;

use std::{
    future::Future,
    path::{Path, PathBuf},
};

use serde_json::Value;
use tokio_postgres::IsolationLevel;
use uuid::Uuid;

use crate::{
    model::normalize_timestamps,
    store::{MemoryStore, RECORD, StoreError, decode},
};

pub(crate) use path::default_backup_path;
pub use restore::{MemoryRestoreError, PreparedMemoryRestore};
pub(crate) use restore::{restore, restore_with_scope};

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("memory backup file operation failed")]
    Io(#[from] std::io::Error),
    #[error("memory backup record encoding failed")]
    Encoding,
    #[error("invalid memory backup record on line {line}: {reason}")]
    Invalid { line: usize, reason: &'static str },
    #[error("memory backup file {} may hold another project's memories", .0.display())]
    OtherProject(PathBuf),
    #[error("memory backup worker failed")]
    Worker(#[from] tokio::task::JoinError),
}

type Result<T> = std::result::Result<T, Error>;

pub(crate) async fn export(
    store: &MemoryStore,
    path: &Path,
    project: Option<&str>,
    after_first_page: impl Future<Output = ()> + Send,
) -> Result<usize> {
    let records = snapshot(store, project, after_first_page).await?;
    let count = records.len();
    let path = path.to_owned();
    let project = project.map(str::to_owned);
    tokio::task::spawn_blocking(move || file::export(&path, &records, project.as_deref()))
        .await??;
    Ok(count)
}

async fn snapshot(
    store: &MemoryStore,
    project: Option<&str>,
    after_first_page: impl Future<Output = ()> + Send,
) -> Result<Vec<Value>> {
    const PAGE_SIZE: i64 = 1000;
    let mut connection = store.pool().get().await.map_err(StoreError::from)?;
    let transaction = connection
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .await
        .map_err(StoreError::from)?;
    let sql = format!(
        "SELECT m.id, ({RECORD})::text AS record FROM memories AS m
         WHERE m.deleted_at IS NULL
           AND ($1::text IS NULL OR m.project_id = $1::text::uuid)
           AND ($2::uuid IS NULL OR m.id > $2)
         ORDER BY m.id LIMIT $3"
    );
    let mut records = Vec::new();
    let mut cursor: Option<Uuid> = None;
    let mut after_first_page = Some(after_first_page);
    loop {
        let page = transaction
            .query(&sql, &[&project, &cursor, &PAGE_SIZE])
            .await
            .map_err(StoreError::from)?;
        for row in &page {
            cursor = Some(row.try_get("id").map_err(StoreError::from)?);
            let mut record = decode(row, "record")?;
            normalize_timestamps(&mut record).map_err(StoreError::from)?;
            records.push(format::backup_record(&record));
        }
        if page.len() < PAGE_SIZE as usize {
            break;
        }
        if let Some(after_first_page) = after_first_page.take() {
            after_first_page.await;
        }
    }
    transaction.commit().await.map_err(StoreError::from)?;
    Ok(records)
}
