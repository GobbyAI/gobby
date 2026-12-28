use std::path::Path;

use gobby_core::child::{CancelSignal, ProviderEnvironment};
use uuid::Uuid;

use super::{Database, Inspection, PostgresBackup, RestoreOptions};
use crate::files_archive::maintenance_claim;

struct UnreachableDatabase;

impl Database for UnreachableDatabase {
    async fn inspect(&self, _: &str) -> Result<Inspection, String> {
        panic!("a foreign claim must be refused before inspection")
    }

    async fn reset(&self, _: &str) -> Result<(), String> {
        panic!("a foreign claim must be refused before reset")
    }

    async fn release_restored_epoch(&self, _: &str) -> Result<Option<Uuid>, String> {
        panic!("a foreign claim must be refused before releasing an epoch")
    }
}

#[tokio::test]
async fn a_foreign_maintenance_claim_is_refused_before_postgres_io() -> Result<(), String> {
    let foreign = tempfile::tempdir().map_err(|error| error.to_string())?;
    let target = tempfile::tempdir().map_err(|error| error.to_string())?;
    let claim = maintenance_claim(foreign.path()).map_err(|error| error.to_string())?;
    let postgres = PostgresBackup::new(target.path().into(), ProviderEnvironment::new());
    let cancel = CancelSignal::new();
    let expected = "Maintenance claim does not hold this Gobby home";

    let backup = postgres
        .backup_with_claim(&UnreachableDatabase, None, &cancel, &claim)
        .await;
    let restore = postgres
        .restore_with_claim(
            &UnreachableDatabase,
            Path::new("unused-backup"),
            RestoreOptions::default(),
            &cancel,
            &claim,
        )
        .await;

    assert_eq!(backup.err().as_deref(), Some(expected));
    assert_eq!(restore.err().as_deref(), Some(expected));
    assert!(!target.path().join("gobby.pid").exists());
    Ok(())
}
