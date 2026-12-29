use std::path::Path;
use std::process::Output;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use assert_cmd::Command;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_runtime::secrets::SecretStore;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};

use super::fixture_database::migrated_database;

const GLOBAL_VALUE: &str = "synthetic-global-secret";
const PROJECT_VALUE: &str = "synthetic-project-secret";
const PROJECT: &str = "c2000000-0000-4000-8000-000000000001";

fn run(home: &Path, url: &str, args: &[&str], stdin: &str) -> Result<Output> {
    let mut command = Command::cargo_bin("gdaemon")?;
    let output = command
        .arg("secrets")
        .args(args)
        .current_dir(home)
        .env_clear()
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("GOBBY_HOME", home)
        .env("GOBBY_DATABASE_URL", url)
        .env("DATABASE_URL", url)
        .env("GOBBY_TEST_PROTECT", "1")
        .write_stdin(stdin.to_owned())
        .timeout(Duration::from_secs(15))
        .output()?;
    for stream in [&output.stdout, &output.stderr] {
        let text = std::str::from_utf8(stream)?;
        assert!(
            !text.contains(GLOBAL_VALUE),
            "global value escaped to stdio"
        );
        assert!(
            !text.contains(PROJECT_VALUE),
            "project value escaped to stdio"
        );
    }
    Ok(output)
}

#[track_caller]
fn assert_output(output: &Output, exit: i32, stdout: &str, stderr: &str) -> Result<()> {
    assert_eq!(output.status.code(), Some(exit));
    assert_eq!(std::str::from_utf8(&output.stdout)?, stdout);
    assert_eq!(std::str::from_utf8(&output.stderr)?, stderr);
    Ok(())
}

fn assert_stored_values(home: &Path, url: &str) -> Result<()> {
    let pool = Arc::new(Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-oneshot-secrets-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?);
    let store = SecretStore::new(pool, home.to_path_buf());
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let global = store.secret("cli_v1b_seeded").await?;
            let project = store
                .secret_scoped("cli_v1b_seeded", Some(PROJECT.parse()?))
                .await?;
            assert!(
                global.as_deref() == Some(GLOBAL_VALUE),
                "wrong global value"
            );
            assert!(
                project.as_deref() == Some(PROJECT_VALUE),
                "wrong project value"
            );
            Ok(())
        })
}

#[test]
fn offline_secrets_preserve_scope_and_guard_deletion() -> Result<()> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = migrated_database(&guard)?;
    let home = tempfile::tempdir()?;
    std::fs::write(
        home.path().join("bootstrap.yaml"),
        format!("mode: standalone\ndatabase_url: {}\n", database.url()),
    )?;
    let secrets = |args: &[&str], stdin: &str| run(home.path(), database.url(), args, stdin);
    let mut db = connect_readwrite_without_grant(database.url())?;
    db.batch_execute(
        "INSERT INTO projects (id, name) VALUES
            ('c2000000-0000-4000-8000-000000000001', 'Secret Project'),
            ('c2000000-0000-4000-8000-000000000002', 'Other Project');",
    )?;

    assert_output(
        &secrets(&["list", "--global", "--project", "Secret Project"], "")?,
        1,
        "",
        "Choose either --project or --global.\n",
    )?;
    assert_output(
        &secrets(&["set", "cli_v1b_seeded", "--stdin", "--global"], " \n")?,
        1,
        "",
        "Error: Secret value cannot be empty.\n",
    )?;
    assert_output(
        &secrets(&["get", "cli_v1b_seeded", "--global"], "")?,
        1,
        "",
        "Secret 'cli_v1b_seeded' not found.\n",
    )?;
    assert_output(
        &secrets(
            &[
                "set",
                "cli_v1b_seeded",
                "--stdin",
                "--global",
                "-d",
                "Global fixture",
            ],
            &format!("{GLOBAL_VALUE}\n"),
        )?,
        0,
        &format!(
            "Received {} characters.\nStored secret 'cli_v1b_seeded' (scope: global).\n",
            GLOBAL_VALUE.len()
        ),
        "",
    )?;
    db.batch_execute(
        r#"INSERT INTO config_store (key, value, source, revision)
            VALUES ('databases.qdrant.api_key', '"$secret:cli_v1b_seeded"', 'seed', 0);"#,
    )?;
    let config_revision = |db: &mut postgres::Client| -> Result<i64> {
        Ok(db
            .query_one("SELECT revision FROM config_state", &[])?
            .get(0))
    };
    let revision_before_project_set = config_revision(&mut db)?;
    assert_output(
        &secrets(
            &[
                "set",
                "cli_v1b_seeded",
                "--stdin",
                "--project",
                "Secret Project",
                "-d",
                "Project fixture",
            ],
            &format!("{PROJECT_VALUE}\n"),
        )?,
        0,
        &format!(
            "Received {} characters.\nStored secret 'cli_v1b_seeded' (scope: project Secret Project).\n",
            PROJECT_VALUE.len()
        ),
        "",
    )?;
    assert_stored_values(home.path(), database.url())?;
    assert_eq!(
        config_revision(&mut db)?,
        revision_before_project_set,
        "a project write must leave the global config revision intact"
    );
    db.batch_execute("DELETE FROM config_store WHERE key = 'databases.qdrant.api_key';")?;

    let ciphertext = "SELECT encrypted_value FROM secrets
        WHERE name = 'cli_v1b_seeded' ORDER BY project_id";
    let values = |db: &mut postgres::Client| -> Result<Vec<String>> {
        Ok(db
            .query(ciphertext, &[])?
            .iter()
            .map(|row| row.get(0))
            .collect())
    };
    let before = values(&mut db)?;
    assert_eq!(before.len(), 2);
    for value in &before {
        assert!(!value.is_empty(), "empty encrypted value");
        assert!(
            !value.contains(GLOBAL_VALUE),
            "global value stored in plaintext"
        );
        assert!(
            !value.contains(PROJECT_VALUE),
            "project value stored in plaintext"
        );
    }

    let global = secrets(&["list", "--global"], "")?;
    let scoped = secrets(&["list", "--project", PROJECT], "")?;
    std::fs::create_dir(home.path().join(".gobby"))?;
    std::fs::write(
        home.path().join(".gobby/project.json"),
        format!(r#"{{"id":"{PROJECT}","name":"Secret Project"}}"#),
    )?;
    let current_project = secrets(&["list"], "")?;
    for (output, expected, hidden) in [
        (global, "Global fixture", "Project fixture"),
        (scoped, "Project fixture", "Global fixture"),
        (current_project, "Project fixture", "Global fixture"),
    ] {
        assert_eq!(output.status.code(), Some(0));
        assert!(output.stderr.is_empty());
        let listing = std::str::from_utf8(&output.stdout)?;
        assert!(listing.contains(expected), "list omitted visible metadata");
        assert!(!listing.contains(hidden), "list included shadowed metadata");
    }

    let delete = ["delete", "cli_v1b_seeded", "--project", PROJECT];
    assert_output(
        &secrets(&delete, "n\n")?,
        1,
        "Delete secret 'cli_v1b_seeded'? [y/N]: ",
        "Aborted!\n",
    )?;
    assert_eq!(values(&mut db)?, before, "declining must keep both rows");

    db.batch_execute(
        r#"INSERT INTO mcp_servers (id, name, project_id, transport, headers) VALUES
            (gen_random_uuid(), 'local-holder', 'c2000000-0000-4000-8000-000000000001',
             'http', '{"Authorization":"Bearer $secret:cli_v1b_seeded"}'),
            (gen_random_uuid(), 'other-holder', 'c2000000-0000-4000-8000-000000000002',
             'http', '{"Authorization":"Bearer $secret:cli_v1b_seeded"}');"#,
    )?;
    let confirmed = ["delete", "cli_v1b_seeded", "--project", PROJECT, "--yes"];
    assert_output(
        &secrets(&confirmed, "")?,
        1,
        "",
        "Secret 'cli_v1b_seeded' is still referenced by stored configuration; not deleted.\n",
    )?;
    assert_eq!(
        values(&mut db)?,
        before,
        "a persisted holder must protect both rows"
    );
    db.batch_execute("DELETE FROM mcp_servers WHERE name = 'local-holder';")?;
    assert_output(
        &secrets(&confirmed, "")?,
        0,
        "Deleted secret 'cli_v1b_seeded'.\n",
        "",
    )?;
    assert_eq!(
        values(&mut db)?,
        &before[..1],
        "only the global row should remain"
    );
    assert_output(
        &secrets(&["get", "cli_v1b_seeded", "--project", PROJECT], "")?,
        0,
        "Secret 'cli_v1b_seeded' exists.\n",
        "",
    )?;
    assert_output(
        &secrets(&confirmed, "")?,
        1,
        "",
        "Secret 'cli_v1b_seeded' not found in project Secret Project scope.\n",
    )?;
    assert_eq!(
        values(&mut db)?,
        &before[..1],
        "delete must not follow read fallback"
    );

    drop(db);
    database.teardown()?;
    Ok(())
}
