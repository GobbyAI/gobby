//! Integration suite for `gobby-maintenance`.
//!
//! Each file is one module of this program, so the crate builds a single integration test
//! binary. All of them are registered before they are written, so that parallel work does not
//! meet in this file.

#[path = "expose.rs"]
mod expose;

#[path = "files_archive.rs"]
mod files_archive;

#[path = "hub_backup_manifest.rs"]
mod hub_backup_manifest;

#[path = "hub_backup_postgres.rs"]
mod hub_backup_postgres;

#[path = "hub_backup_restore.rs"]
mod hub_backup_restore;

#[path = "hub_backup_run.rs"]
mod hub_backup_run;

#[path = "hub_backup_stores.rs"]
mod hub_backup_stores;

#[path = "hub_backup_verify.rs"]
mod hub_backup_verify;

#[path = "managed_falkordb.rs"]
mod managed_falkordb;

#[path = "managed_services.rs"]
mod managed_services;

#[path = "pack.rs"]
mod pack;

#[path = "postgres_backup.rs"]
mod postgres_backup;

#[path = "rotation.rs"]
mod rotation;
