use std::fs;
use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};

use super::*;
use crate::auth_family::password::verify_password_hash;
use crate::auth_family::sessions::AuthSessions;

const EMAIL: &str = "auth-credentials-fixture@example.invalid";
const OLD_PASSWORD: &str = "fixture-previous-password";
const NEW_PASSWORD: &str = "fixture-replacement-password";

#[test]
fn auth_credentials_checks_confirmation_and_updates_only_the_sole_user() -> Result<()> {
    let base = database_url_for_tests()?;
    let guard = check_test_hub(Some(&base), &|name| std::env::var(name).ok(), None)?;
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    let home = tempfile::tempdir()?;
    fs::create_dir(home.path().join(".gobby"))?;
    fs::write(home.path().join(".gobby/bootstrap.yaml"), "{}\n")?;
    let mut client = connect_readwrite_without_grant(database.url())?;
    let old_hash = hash_password(OLD_PASSWORD)?;
    let id = uuid::Uuid::new_v4();
    client.execute(
        "INSERT INTO users (id, email, name, password_hash) VALUES ($1, $2, 'Fixture', $3)",
        &[&id, &EMAIL, &old_hash],
    )?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let sessions = AuthSessions::new(Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-auth-credentials-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?));
    let user = id.to_string();
    assert!(verify_password_hash(OLD_PASSWORD, &old_hash));
    assert!(
        runtime
            .block_on(sessions.create_verified(&user, &old_hash, false))?
            .is_some()
    );
    let select = "SELECT password_hash FROM users WHERE id = $1";
    let session_count = "SELECT count(*) FROM auth_sessions WHERE user_id = $1";
    let perform = |lines: String, output: &mut Vec<u8>| {
        let mut input = Cursor::new(lines);
        reset(
            || activation::refusal_for_test("auth credentials", home.path()),
            || connect_readwrite_without_grant(database.url()),
            |_| read_piped_line(&mut input),
            output,
        )
    };

    let mut refused = Vec::new();
    assert!(
        perform(
            format!("{NEW_PASSWORD}\nfixture-different-confirmation\n"),
            &mut refused
        )
        .is_err()
    );
    let stdout = std::str::from_utf8(&refused)?;
    assert!(stdout.contains("The two entered values do not match."));
    assert!(!stdout.contains(NEW_PASSWORD));
    let unchanged: String = client.query_one(select, &[&id])?.get(0);
    assert!(
        unchanged == old_hash,
        "a refused reset changed the stored hash"
    );
    assert_eq!(client.query_one(session_count, &[&id])?.get::<_, i64>(0), 1);

    let mut updated = Vec::new();
    perform(format!("{NEW_PASSWORD}\n{NEW_PASSWORD}\n"), &mut updated)?;
    let stdout = std::str::from_utf8(&updated)?;
    assert!(
        stdout
            == format!("Resetting web UI password for {EMAIL}.\nPassword updated for {EMAIL}.\n")
    );
    let stored: String = client.query_one(select, &[&id])?.get(0);
    assert!(verify_password_hash(NEW_PASSWORD, &stored));
    assert_eq!(client.query_one(session_count, &[&id])?.get::<_, i64>(0), 0);
    assert!(
        runtime
            .block_on(sessions.create_verified(&user, &old_hash, false))?
            .is_none()
    );
    assert_eq!(client.query_one(session_count, &[&id])?.get::<_, i64>(0), 0);
    assert!(
        runtime
            .block_on(sessions.create_verified(&user, &stored, false))?
            .is_some()
    );
    assert_eq!(client.query_one(session_count, &[&id])?.get::<_, i64>(0), 1);
    Ok(())
}
