//! Offline auth credential reset with a temporary home and migrated run database.

use std::path::Path;
use std::process::Output;
use std::time::Duration;

use anyhow::{Context, Result};
use assert_cmd::Command;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_daemon::auth_family::password::verify_password_hash;

use crate::fixture_database::ready_database;

const EMAIL: &str = "test-user@gobby.local";
const OLD_HASH: &str = "fixture-hash-before-reset";
const NEW_PASSWORD: &str = "fixture-auth-credentials-reset";

fn reset(home: &Path, url: &str, stdin: String) -> Result<Output> {
    Ok(Command::cargo_bin("gdaemon")?
        .arg("auth-credentials")
        .current_dir(home)
        .env_clear()
        .env("GOBBY_HOME", home)
        .env("GOBBY_DATABASE_URL", url)
        .env("DATABASE_URL", url)
        .env("GOBBY_TEST_PROTECT", "1")
        .write_stdin(stdin)
        .timeout(Duration::from_secs(30))
        .output()?)
}

#[test]
fn auth_credentials_checks_confirmation_and_updates_only_the_sole_user() -> Result<()> {
    let database = ready_database().context("allocate isolated credentials database")?;
    let mut client = connect_readwrite_without_grant(database.url())?;
    client.execute(
        "INSERT INTO users (id, email, name, password_hash) VALUES \
         ('57000000-0000-4000-8000-000000000001', $1, 'Fixture', $2)",
        &[&EMAIL, &OLD_HASH],
    )?;
    let home = tempfile::tempdir()?;
    let select = "SELECT password_hash FROM users WHERE email = $1";

    let mismatched = reset(
        home.path(),
        database.url(),
        format!("{NEW_PASSWORD}\nfixture-different-confirmation\n"),
    )?;
    assert_eq!(mismatched.status.code(), Some(1));
    let stdout = std::str::from_utf8(&mismatched.stdout)?;
    let stderr = std::str::from_utf8(&mismatched.stderr)?;
    assert!(stdout.contains("The two entered values do not match."));
    assert!(!stdout.contains(NEW_PASSWORD) && !stderr.contains(NEW_PASSWORD));
    let unchanged: String = client.query_one(select, &[&EMAIL])?.get(0);
    assert!(
        unchanged == OLD_HASH,
        "a refused reset changed the stored value"
    );

    let updated = reset(
        home.path(),
        database.url(),
        format!("{NEW_PASSWORD}\n{NEW_PASSWORD}\n"),
    )?;
    assert_eq!(updated.status.code(), Some(0));
    let stdout = std::str::from_utf8(&updated.stdout)?;
    let stderr = std::str::from_utf8(&updated.stderr)?;
    assert_eq!(
        stdout,
        "Resetting web UI password for test-user@gobby.local.\n\
         Password updated for test-user@gobby.local.\n"
    );
    assert!(!stdout.contains(NEW_PASSWORD) && !stderr.contains(NEW_PASSWORD));
    let stored: String = client.query_one(select, &[&EMAIL])?.get(0);
    assert!(verify_password_hash(NEW_PASSWORD, &stored));
    Ok(())
}
