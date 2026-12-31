use std::{fs, os::unix::fs::symlink, path::Path};

use gobby_core::child::{CancelSignal, ProviderEnvironment};
use uuid::Uuid;

use super::{Database, Inspection, PostgresBackup, RestoreOptions};
use crate::files_archive::{FilesArchiveError, HomeClaim, maintenance_claim};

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

#[tokio::test]
async fn a_matching_maintenance_claim_reaches_bootstrap_lookup_and_stays_held()
-> Result<(), Box<dyn std::error::Error>> {
    let home = tempfile::tempdir()?;
    let claim = maintenance_claim(home.path())?;
    let expected =
        "PostgreSQL bootstrap DSN is not configured. Run `gobby postgres install` first.";
    let (backup, restore) = borrowed_errors(home.path(), &claim).await;

    assert_eq!(backup.as_deref(), Some(expected));
    assert_eq!(restore.as_deref(), Some(expected));
    assert!(matches!(
        maintenance_claim(home.path()),
        Err(FilesArchiveError::Busy)
    ));
    drop(claim);
    let _next = maintenance_claim(home.path())?;
    Ok(())
}

#[tokio::test]
async fn a_linked_home_is_accepted_until_its_target_changes()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let other = root.path().join("other");
    let link = root.path().join("link");
    fs::create_dir(&home)?;
    fs::create_dir(&other)?;
    symlink(&home, &link)?;
    let claim = maintenance_claim(&link)?;
    let expected =
        "PostgreSQL bootstrap DSN is not configured. Run `gobby postgres install` first.";
    let (backup, restore) = borrowed_errors(&link, &claim).await;
    assert_eq!(backup.as_deref(), Some(expected));
    assert_eq!(restore.as_deref(), Some(expected));

    fs::remove_file(&link)?;
    symlink(&other, &link)?;
    assert_claim_refused(&link, &claim).await;
    assert!(matches!(
        maintenance_claim(&home),
        Err(FilesArchiveError::Busy)
    ));
    Ok(())
}

async fn assert_claim_refused(home: &Path, claim: &HomeClaim) {
    let expected = "Maintenance claim does not hold this Gobby home";
    let (backup, restore) = borrowed_errors(home, claim).await;
    assert_eq!(backup.as_deref(), Some(expected));
    assert_eq!(restore.as_deref(), Some(expected));
    assert!(!home.join("gobby.pid").exists());
    assert!(!home.join("gobby.pid.lock").exists());
}

async fn borrowed_errors(home: &Path, claim: &HomeClaim) -> (Option<String>, Option<String>) {
    let postgres = PostgresBackup::new(home.into(), ProviderEnvironment::new());
    let cancel = CancelSignal::new();

    let backup = postgres
        .backup_with_claim(&UnreachableDatabase, None, &cancel, Some(claim), None)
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

    (backup.err(), restore.err())
}
