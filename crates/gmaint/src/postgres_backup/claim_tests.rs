use std::{fs, path::Path};

use gobby_core::child::{CancelSignal, ProviderEnvironment};
use uuid::Uuid;

use super::{Database, Inspection, PostgresBackup, RestoreOptions};
use crate::files_archive::{HomeClaim, maintenance_claim};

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
async fn a_foreign_maintenance_claim_is_refused_before_postgres_io()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let foreign = root.path().join("foreign");
    let target = root.path().join("target");
    fs::create_dir(&foreign)?;
    fs::create_dir(&target)?;
    let claim = maintenance_claim(&foreign)?;
    assert_claim_refused(&target, &claim).await;

    fs::rename(&foreign, root.path().join("original"))?;
    fs::create_dir(&foreign)?;
    assert_claim_refused(&foreign, &claim).await;
    Ok(())
}

async fn assert_claim_refused(home: &Path, claim: &HomeClaim) {
    let postgres = PostgresBackup::new(home.into(), ProviderEnvironment::new());
    let cancel = CancelSignal::new();
    let expected = "Maintenance claim does not hold this Gobby home";

    let backup = postgres
        .backup_with_claim(&UnreachableDatabase, None, &cancel, Some(claim))
        .await;
    let restore = postgres
        .restore_with_claim(
            &UnreachableDatabase,
            Path::new("unused-backup"),
            RestoreOptions::default(),
            &cancel,
            Some(claim),
        )
        .await;

    assert_eq!(backup.err().as_deref(), Some(expected));
    assert_eq!(restore.err().as_deref(), Some(expected));
    assert!(!home.join("gobby.pid").exists());
    assert!(!home.join("gobby.pid.lock").exists());
}
