//! `gdaemon status-read`.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use assert_cmd::Command;
use gobby_core::dependencies::{DependencyState, DependencyStatus};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::schema_identity;
use gobby_runtime::secrets::SecretStore;
use gobby_test_support::database::RunDatabase;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::fixture_database::migrated_database;

fn status_database() -> anyhow::Result<RunDatabase> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    migrated_database(&guard)
}

fn status_read(home: &Path, url: &str) -> anyhow::Result<Output> {
    prepare_status_home(home, url)?;
    run_status_read(home, url)
}

fn prepare_status_home(home: &Path, url: &str) -> anyhow::Result<()> {
    let bootstrap = home.join("bootstrap.yaml");
    std::fs::write(
        &bootstrap,
        format!("mode: standalone\ndatabase_url: {url}\n"),
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        std::fs::set_permissions(&bootstrap, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn run_status_read(home: &Path, url: &str) -> anyhow::Result<Output> {
    Ok(status_command(home, url)?.output()?)
}

fn status_command(home: &Path, url: &str) -> anyhow::Result<Command> {
    let mut command = Command::cargo_bin("gdaemon")?;
    command
        .arg("status-read")
        .current_dir(home)
        .env("GOBBY_HOME", home)
        .env("GOBBY_DATABASE_URL", url)
        .env("DATABASE_URL", url)
        .env("GOBBY_TEST_PROTECT", "1")
        .env_remove("GOBBY_SCHEMA_TEST_DATABASE_URL")
        .env_remove("GOBBY_AGENT_RUN_ID")
        .env_remove("GOBBY_MANAGED_EXECUTION_ID")
        .env_remove("GOBBY_MANAGED_EXECUTION_BOOTSTRAP")
        .env_remove("GOBBY_AGENT_API_TOKEN")
        .timeout(Duration::from_secs(15));
    Ok(command)
}

/// The warning looks at every chat candidate, not only at the first.
#[test]
fn a_claude_candidate_without_its_cli_is_a_mismatch() -> anyhow::Result<()> {
    let database = status_database()?;
    let home = tempfile::tempdir()?;
    let no_cli = tempfile::tempdir()?;
    prepare_status_home(home.path(), database.url())?;
    let mut client = connect_readwrite_without_grant(database.url())?;
    for (candidates, warns) in [
        (
            r#"[{"candidate": "codex/m"}, {"candidate": "claude/opus"}]"#,
            true,
        ),
        (r#"["codex/m", "claude/opus"]"#, true),
        (r#"[{"candidate": "codex/claude"}]"#, false),
    ] {
        client.execute(
            "INSERT INTO config_store (key, value) VALUES ('chat.candidates', $1) \
             ON CONFLICT (key) DO UPDATE SET value = $1",
            &[&candidates],
        )?;
        let mut command = status_command(home.path(), database.url())?;
        let report = read_report(&command.env("PATH", no_cli.path()).output()?)?;
        let issues = report["config_mismatches"].as_array();
        let issues = issues.context("the config mismatches")?;
        let warned = issues
            .iter()
            .any(|issue| issue["subsystem"] == "Claude Code");
        assert_eq!(warned, warns, "{candidates}: {issues:?}");
    }
    drop(client);
    database.teardown()?;
    Ok(())
}

fn read_report(output: &Output) -> anyhow::Result<Value> {
    assert!(output.status.success(), "status-read exited unsuccessfully");
    Ok(serde_json::from_slice(&output.stdout)?)
}

#[test]
fn sections_match_python() -> anyhow::Result<()> {
    let database = status_database()?;
    let home = tempfile::tempdir()?;
    let mut client = connect_readwrite_without_grant(database.url())?;
    client.execute(
        "INSERT INTO config_store (key, value) VALUES ('ai.embeddings.dim', '0')",
        &[],
    )?;
    let report = read_report(&status_read(home.path(), database.url())?)?;

    for section in [
        "schema",
        "git_hooks",
        "embedding_provider",
        "config_mismatches",
        "postgres",
        "qdrant",
        "falkordb",
        "exposures",
        "srt",
    ] {
        assert!(report.get(section).is_some(), "missing {section}");
        if section != "srt" {
            assert!(report[section].get("error").is_none(), "failed {section}");
        }
    }
    assert_eq!(
        report["schema"]["database_head"],
        schema_identity().latest_asset.version
    );
    assert_eq!(report["embedding_provider"]["provider"], "none");
    assert_eq!(report["postgres"]["host"], "127.0.0.1");
    assert_eq!(
        report["postgres"]["database"],
        database.name().context("run database has no name")?
    );
    assert_eq!(report["qdrant"]["installed"], false);
    assert_eq!(report["qdrant"]["healthy"], false);
    assert_eq!(report["falkordb"]["installed"], false);
    assert_eq!(report["falkordb"]["healthy"], false);
    assert_eq!(
        report["exposures"],
        serde_json::json!({"ui": null, "mcp": null})
    );
    drop(client);
    database.teardown()?;
    Ok(())
}

#[test]
fn one_failure_keeps_the_other_sections() -> anyhow::Result<()> {
    let database = status_database()?;
    let home = tempfile::tempdir()?;
    let mut client = connect_readwrite_without_grant(database.url())?;
    client
        .batch_execute("ALTER TABLE schema_migrations RENAME COLUMN version TO fixture_version")?;

    let report = read_report(&status_read(home.path(), database.url())?)?;
    assert_eq!(report["schema"]["error"]["class"], "postgres_query_failed");
    assert_eq!(
        report["postgres"]["database"],
        database.name().context("run database has no name")?
    );
    assert_eq!(report["qdrant"]["installed"], false);
    assert_eq!(report["falkordb"]["installed"], false);
    assert_eq!(
        report["exposures"],
        serde_json::json!({"ui": null, "mcp": null})
    );
    assert!(report["srt"]["state"].is_string());
    drop(client);
    database.teardown()?;
    Ok(())
}

#[test]
fn no_credential_is_printed() -> anyhow::Result<()> {
    let database = status_database()?;
    let home = tempfile::tempdir()?;
    let secret = "fixture-embedding-secret-do-not-render";
    let pool = Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-status-read-credential-fixture".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?);
    let secrets = SecretStore::new(pool, home.path().to_path_buf());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(secrets.set_in("status_read_key", secret, "integration", None, None))?;
    drop(secrets);
    drop(runtime);
    let mut client = connect_readwrite_without_grant(database.url())?;
    client.batch_execute(
        "INSERT INTO config_store (key, value, is_secret) VALUES \
         ('ai.embeddings.api_key', '$secret:status_read_key', true), \
         ('ai.embeddings.model', 'text-embedding-3-small', false)",
    )?;

    let output = status_read(home.path(), database.url())?;
    for bytes in [&output.stdout, &output.stderr] {
        let text = std::str::from_utf8(bytes)?;
        assert!(!text.contains(database.url()), "database URL was printed");
        assert!(!text.contains(secret), "embedding API key was printed");
        assert!(
            !text.contains("$secret:status_read_key"),
            "secret binding was printed"
        );
    }
    let report = read_report(&output)?;
    assert_eq!(report["embedding_provider"]["provider"], "openai");
    drop(client);
    database.teardown()?;
    Ok(())
}

#[test]
fn configured_urls_do_not_reveal_credentials() -> anyhow::Result<()> {
    let database = status_database()?;
    let home = tempfile::tempdir()?;
    let address = "127.0.0.1:0";
    let qdrant = format!("http://qdrant-user:qdrant-password@{address}?token=qdrant-token");
    let embedding = format!("http://embed-user:embed-password@{address}?token=embed-token");
    let mut client = connect_readwrite_without_grant(database.url())?;
    client.execute(
        "INSERT INTO config_store (key, value) VALUES \
         ('databases.qdrant.url', $1), ('ai.embeddings.api_base', $2)",
        &[&qdrant, &embedding],
    )?;

    let output = status_read(home.path(), database.url())?;
    for bytes in [&output.stdout, &output.stderr] {
        let text = std::str::from_utf8(bytes)?;
        for private in [
            "qdrant-user",
            "qdrant-password",
            "qdrant-token",
            "embed-user",
            "embed-password",
            "embed-token",
        ] {
            assert!(!text.contains(private), "URL credential was printed");
        }
    }
    let report = read_report(&output)?;
    assert_eq!(report["qdrant"]["url"], format!("http://{address}"));
    assert_eq!(
        report["embedding_provider"]["provider"],
        "openai-compatible"
    );
    drop(client);
    database.teardown()?;
    Ok(())
}

#[test]
fn falkor_authenticates_and_only_checks_for_an_absent_key() -> anyhow::Result<()> {
    let database = status_database()?;
    let home = tempfile::tempdir()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let pool = Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-status-read-falkor-fixture".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?);
    let secrets = SecretStore::new(pool, home.path().to_path_buf());
    let mut client = connect_readwrite_without_grant(database.url())?;
    client.batch_execute(
        "INSERT INTO config_store (key, value, is_secret) VALUES \
         ('databases.falkordb.host', '127.0.0.1', false), \
         ('databases.falkordb.password', '$secret:status_read_falkor', true)",
    )?;

    for (password, authorized) in [("fixture-falkor-password", true), ("wrong-password", false)] {
        runtime.block_on(secrets.set_in(
            "status_read_falkor",
            password,
            "integration",
            None,
            None,
        ))?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port().to_string();
        client.execute(
            "INSERT INTO config_store (key, value, is_secret) VALUES \
             ('databases.falkordb.port', $1, false) \
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
            &[&port],
        )?;
        let (observed, output) = runtime.block_on(async {
            let listener = tokio::net::TcpListener::from_std(listener)?;
            let home = home.path().to_path_buf();
            let url = database.url().to_owned();
            let child = tokio::task::spawn_blocking(move || status_read(&home, &url));
            let (observed, output) = tokio::join!(
                tokio::time::timeout(Duration::from_secs(15), falkor_fixture(listener)),
                child,
            );
            anyhow::Ok((observed??, output??))
        })?;

        assert_eq!(observed, authorized, "unexpected EXISTS command");
        let report = read_report(&output)?;
        let falkor = &report["falkordb"];
        if authorized {
            assert_eq!(falkor["healthy"], true);
        } else {
            assert_eq!(falkor["error"]["class"], "falkor_unavailable");
        }
        for bytes in [&output.stdout, &output.stderr] {
            assert!(!std::str::from_utf8(bytes)?.contains(password));
        }
    }
    drop(secrets);
    drop(runtime);
    drop(client);
    database.teardown()?;
    Ok(())
}

async fn falkor_fixture(listener: tokio::net::TcpListener) -> anyhow::Result<bool> {
    let (stream, _) = listener.accept().await?;
    let mut stream = BufReader::new(stream);
    let mut observed_auth = false;
    let mut authenticated = false;
    let mut observed_exists = false;
    let mut line = String::new();
    while stream.read_line(&mut line).await? != 0 {
        let count: usize = line
            .trim_end()
            .strip_prefix('*')
            .context("RESP array")?
            .parse()?;
        let mut arguments = Vec::new();
        for _ in 0..count {
            line.clear();
            stream.read_line(&mut line).await?;
            let length: usize = line
                .trim_end()
                .strip_prefix('$')
                .context("RESP bulk string")?
                .parse()?;
            line.clear();
            stream.read_line(&mut line).await?;
            let argument = line.strip_suffix("\r\n").context("RESP line ending")?;
            anyhow::ensure!(argument.len() == length, "invalid RESP argument length");
            arguments.push(argument.to_owned());
        }
        let reply = match arguments
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .as_slice()
        {
            ["AUTH", password] if !observed_auth => {
                observed_auth = true;
                authenticated = *password == "fixture-falkor-password";
                if authenticated {
                    "+OK\r\n"
                } else {
                    "-WRONGPASS invalid password\r\n"
                }
            }
            ["CLIENT", "SETINFO", "LIB-NAME" | "LIB-VER", _] => {
                if authenticated {
                    "+OK\r\n"
                } else {
                    "-NOAUTH authentication required\r\n"
                }
            }
            ["EXISTS", "gobby-status-read"] if authenticated && !observed_exists => {
                observed_exists = true;
                ":0\r\n"
            }
            _ => anyhow::bail!("unexpected command sent to the read-only Falkor fixture"),
        };
        stream.get_mut().write_all(reply.as_bytes()).await?;
        line.clear();
    }
    anyhow::ensure!(observed_auth, "Falkor connection skipped authentication");
    Ok(observed_exists)
}

#[test]
fn errors_are_fixed_classes() -> anyhow::Result<()> {
    let database = status_database()?;
    let home = tempfile::tempdir()?;
    let mut client = connect_readwrite_without_grant(database.url())?;
    client.batch_execute(
        "ALTER TABLE config_store RENAME TO fixture_config_store;
         INSERT INTO fixture_config_store (key, value) VALUES ('ai.embeddings.dim', '0');
         CREATE FUNCTION fixture_status_value() RETURNS text LANGUAGE plpgsql VOLATILE AS $$
         BEGIN
             RAISE EXCEPTION 'fixture-private-primary-error'
                 USING DETAIL = 'fixture-private-database-detail';
         END;
         $$;
         CREATE VIEW config_store AS SELECT key, fixture_status_value() AS value,
             source, is_secret, updated_at, revision FROM fixture_config_store;",
    )?;
    let output = status_read(home.path(), database.url())?;
    for bytes in [&output.stdout, &output.stderr] {
        let text = std::str::from_utf8(bytes)?;
        assert!(!text.contains("fixture-private-primary-error"));
        assert!(!text.contains("fixture-private-database-detail"));
    }
    let report = read_report(&output)?;
    assert_eq!(
        report["embedding_provider"],
        serde_json::json!({"error": {
            "class": "postgres_query_failed",
            "message": "PostgreSQL status query failed"
        }})
    );
    drop(client);
    database.teardown()?;
    Ok(())
}

#[test]
fn srt_needs_no_hub() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    // Reserve the address without providing a PostgreSQL server or using the shared test hub.
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let password = "fixture-password-do-not-render";
    let url = format!(
        "postgresql://gobby_test:{password}@{}/gobby_test?connect_timeout=1",
        listener.local_addr()?
    );
    let output = status_read(home.path(), &url)?;

    let stdout = String::from_utf8(output.stdout)?;
    let stderr = String::from_utf8(output.stderr)?;
    assert!(!stdout.contains(password));
    assert!(!stderr.contains(password));
    assert!(output.status.success(), "status-read failed: {stderr}");
    let payload: Value = serde_json::from_str(&stdout)?;
    let postgres_error = &payload["postgres"]["error"];
    assert_eq!(postgres_error["class"], "hub_unavailable");
    assert_eq!(postgres_error["message"], "PostgreSQL hub unavailable");
    let srt: DependencyStatus = serde_json::from_value(payload["srt"].clone())?;
    if cfg!(unix) {
        assert_eq!(srt.state, DependencyState::Missing);
        assert_eq!(srt.error.as_deref(), Some("SRT installation is missing"));
        assert!(srt.expected_version.is_some());
    } else {
        assert_eq!(srt.state, DependencyState::Unavailable);
        assert_eq!(
            srt.error.as_deref(),
            Some("SRT is unavailable on this platform")
        );
    }
    assert!(srt.path.is_none());
    assert!(!home.path().join("tools/srt").exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn srt_busy_lock_does_not_wait() -> anyhow::Result<()> {
    use std::fs::{File, create_dir_all};

    use gobby_daemon::nodes::agents::sandbox::runtime::SRT_VERSION;

    let home = tempfile::tempdir()?;
    let srt_root = home.path().join("tools/srt");
    create_dir_all(srt_root.join(SRT_VERSION))?;
    let lock = File::create_new(srt_root.join(format!(".{SRT_VERSION}.lock")))?;
    lock.try_lock()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!(
        "postgresql://gobby_test@{}/gobby_test?connect_timeout=1",
        listener.local_addr()?
    );

    // Keep the exclusive lock held until the bounded subprocess has returned.
    let output = status_read(home.path(), &url)?;
    assert!(
        output.status.success(),
        "status-read did not finish under a held lock"
    );
    let payload: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(payload["srt"]["state"], "unavailable");
    assert_eq!(payload["srt"]["error"], "SRT installation is busy");
    assert!(payload["srt"]["path"].is_null());
    Ok(())
}

#[cfg(unix)]
#[test]
fn srt_corrupt_receipt_is_invalid() -> anyhow::Result<()> {
    use std::fs::{File, create_dir_all, write};

    use gobby_daemon::nodes::agents::sandbox::runtime::SRT_VERSION;

    let home = tempfile::tempdir()?;
    let srt_root = home.path().join("tools/srt");
    let install = srt_root.join(SRT_VERSION);
    create_dir_all(&install)?;
    File::create_new(srt_root.join(format!(".{SRT_VERSION}.lock")))?;
    write(install.join("receipt.json"), "corrupted-receipt-marker")?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!(
        "postgresql://gobby_test@{}/gobby_test?connect_timeout=1",
        listener.local_addr()?
    );

    let output = status_read(home.path(), &url)?;
    let report = read_report(&output)?;
    assert_eq!(report["srt"]["state"], "invalid");
    assert_eq!(report["srt"]["error"], "SRT installation is invalid");
    assert!(report["srt"]["path"].is_null());
    assert!(!std::str::from_utf8(&output.stdout)?.contains("corrupted-receipt-marker"));
    Ok(())
}

#[test]
fn the_read_changes_no_row() -> anyhow::Result<()> {
    let database = status_database()?;
    let home = tempfile::tempdir()?;
    prepare_status_home(home.path(), database.url())?;
    let pool = Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-status-read-nowrite-fixture".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let secrets = SecretStore::new(pool, home.path().to_path_buf());
    runtime.block_on(secrets.set_in(
        "status_read_nowrite",
        "fixture-read-only-secret",
        "integration",
        None,
        None,
    ))?;
    drop(secrets);
    drop(runtime);
    let mut client = connect_readwrite_without_grant(database.url())?;
    client.batch_execute(
        "INSERT INTO config_store (key, value, is_secret) VALUES \
         ('status_read.contract_fixture', 'preserve this row', false), \
         ('ai.embeddings.api_key', '$secret:status_read_nowrite', true), \
         ('ai.embeddings.model', 'text-embedding-3-small', false)",
    )?;
    // Include xmin so even an update that sets a column to its existing value is visible.
    let snapshot_sql = client.query(
        "SELECT format('SELECT row_to_json(t)::text, t.xmin::text FROM %I.%I AS t \
         ORDER BY 1, 2', schemaname, tablename) \
         FROM pg_tables WHERE schemaname = 'public' ORDER BY tablename",
        &[],
    )?;
    let mut snapshot = || -> anyhow::Result<Vec<Vec<(String, String)>>> {
        snapshot_sql
            .iter()
            .map(|query| {
                let sql: &str = query.get(0);
                let rows = client.query(sql, &[])?;
                Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
            })
            .collect()
    };
    let before = snapshot()?;
    let files_before = home_paths(home.path())?;

    let output = run_status_read(home.path(), database.url())?;
    let payload = read_report(&output)?;
    assert!(payload["postgres"]["error"].is_null());
    assert_eq!(payload["embedding_provider"]["provider"], "openai");

    assert!(snapshot()? == before, "status-read changed a row");
    assert_eq!(home_paths(home.path())?, files_before);
    drop(client);
    database.teardown()?;
    Ok(())
}

fn home_paths(root: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut pending = vec![root.to_path_buf()];
    let mut paths = Vec::new();
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                pending.push(entry.path());
            }
            paths.push(entry.path());
        }
    }
    paths.sort();
    Ok(paths)
}
