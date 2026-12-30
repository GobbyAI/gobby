use assert_cmd::Command;
use gobby_core::schema::schema_identity;

const DATABASE_URL_ENV: &str = "GOBBY_DATABASE_URL";
const SECRET_DSN: &str = "postgresql://schema_user:do-not-leak@127.0.0.1:1/gobby";

#[cfg(unix)]
#[test]
fn serve_logs_unavailable_singleton() -> anyhow::Result<()> {
    use gobby_daemon::lifecycle::pid_file::{Role, claim_pid_file};

    let home = tempfile::tempdir()?;
    gobby_core::durable_file::durable_replace(
        &home.path().join("bootstrap.yaml"),
        b"mode: standalone\ndatabase_url: postgresql://gobby_test@127.0.0.1:1/gobby_test\n",
        0o600,
    )?;
    std::fs::write(
        home.path().join("machine_id"),
        "21000000-0000-4000-8000-000000000002",
    )?;
    let pid_file = home.path().join("gobby.pid");
    let _claim = claim_pid_file(&pid_file, Role::Maintenance)?
        .expect("isolated singleton claim must be available");
    let output = Command::cargo_bin("gdaemon")?
        .arg("serve")
        .env("GOBBY_HOME", home.path())
        .env_remove("GOBBY_SERVICE_LAUNCH")
        .env_remove("GOBBY_SERVICE_NONCE")
        .timeout(std::time::Duration::from_secs(10))
        .output()?;
    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        output.status.success(),
        "serve exited with {}: {stderr}",
        output.status
    );
    assert!(
        stderr.contains("runtime singleton claim unavailable"),
        "serve must explain its exit: {stderr}"
    );
    assert!(stderr.contains(&pid_file.display().to_string()));
    assert!(!pid_file.exists(), "serve must not replace the held claim");
    Ok(())
}

#[cfg(unix)]
#[test]
fn s11_rejects_unverified_claim_before_startup() -> anyhow::Result<()> {
    let mut failures = Vec::new();
    for (args, fd) in [
        (&["serve"][..], "s11-invalid-fd"),
        (&["schema", "version", "--json"][..], "3"),
    ] {
        let home = tempfile::tempdir()?;
        let bootstrap = concat!(
            "mode: standalone\n",
            "daemon_port: 0\n",
            "websocket_port: 0\n",
            "database_url: postgresql://gobby_test@127.0.0.1:1/gobby_test\n"
        );
        let bootstrap_path = home.path().join("bootstrap.yaml");
        std::fs::write(&bootstrap_path, bootstrap)?;
        let output = Command::cargo_bin("gdaemon")?
            .args(args)
            .env_clear()
            .env("GOBBY_HOME", home.path())
            .env("GOBBY_SINGLETON_LOCK_FD", fd)
            .env("GOBBY_SINGLETON_LOCK_ROLE", "maintenance")
            .env("GOBBY_SINGLETON_LOCK_GENERATION", "1")
            .current_dir(home.path())
            .timeout(std::time::Duration::from_secs(10))
            .output()?;
        let stderr = String::from_utf8(output.stderr)?;
        let fixed_diagnostic = stderr.lines().any(|line| {
            matches!(
                line,
                "inherited singleton claim could not be verified"
                    | "Error: inherited singleton claim could not be verified"
            )
        });
        // The fixed refusal must precede PID, sidecar and signing-material writes.
        let entries = std::fs::read_dir(home.path())?
            .map(|entry| entry.map(|file| file.file_name()))
            .collect::<std::io::Result<Vec<_>>>()?;
        let home_unchanged = entries == [std::ffi::OsString::from("bootstrap.yaml")]
            && std::fs::read(&bootstrap_path)? == bootstrap.as_bytes();
        if output.status.success()
            || !fixed_diagnostic
            || !output.stdout.is_empty()
            || !home_unchanged
        {
            failures.push(format!(
                "{args:?}: exited {}, home entries {entries:?}, stderr: {stderr}",
                output.status
            ));
        }
    }
    assert!(failures.is_empty(), "bad handoff:\n{}", failures.join("\n"));
    Ok(())
}

#[test]
fn verify_connection_failure_is_retryable_and_redacted() -> anyhow::Result<()> {
    let output = Command::cargo_bin("gdaemon")?
        .args(["schema", "verify"])
        .env("GOBBY_DATABASE_URL", SECRET_DSN)
        .output()?;
    assert_eq!(output.status.code(), Some(75));
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("failed to connect"));
    assert!(!stderr.contains("do-not-leak"));
    assert!(!stderr.contains("schema_user"));
    Ok(())
}

#[test]
fn schema_help_exposes_test_schema_sweep() -> anyhow::Result<()> {
    let output = Command::cargo_bin("gdaemon")?
        .args(["schema", "--help"])
        .output()?;
    let stdout = String::from_utf8(output.stdout.clone())?;

    assert!(output.status.success(), "{output:?}");
    assert!(stdout.contains("sweep-test-schemas"), "{stdout}");
    Ok(())
}

#[test]
fn version_json_reports_exact_schema_identity_contract() -> anyhow::Result<()> {
    let output = Command::cargo_bin("gdaemon")?
        .args(["schema", "version", "--json"])
        .output()?;

    assert!(output.status.success(), "{output:?}");
    let identity: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let fields = identity
        .as_object()
        .expect("schema identity must be a JSON object");
    // serde_json's preserve_order keeps emitted key order, so compare the exact set sorted.
    let mut keys = fields.keys().map(String::as_str).collect::<Vec<_>>();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "assets_root_hash",
            "baseline_checksum",
            "baseline_version",
            "latest_checksum",
            "latest_version",
            "runner_protocol",
        ]
    );
    // The value pin lives once, in gcore's schema_contract.rs. What this test owns is
    // the CLI mapping: every embedded field has to reach the published JSON under its
    // contract name, and `schema_identity` renames all six on the way out. Restating
    // the checksums here made this a sixth place a schema bump had to be remembered,
    // and it was the one missed at 432.
    let embedded = schema_identity();
    assert_eq!(
        identity["runner_protocol"],
        embedded.runner_protocol_version
    );
    assert_eq!(identity["baseline_version"], embedded.baseline.version);
    assert_eq!(identity["baseline_checksum"], embedded.baseline.checksum);
    assert_eq!(identity["latest_version"], embedded.latest_asset.version);
    assert_eq!(identity["latest_checksum"], embedded.latest_asset.checksum);
    assert_eq!(identity["assets_root_hash"], embedded.root_hash);
    assert_eq!(
        identity["assets_root_hash"].as_str().map(str::len),
        Some(64)
    );
    Ok(())
}

#[test]
fn apply_ignores_checkout_identity_environment() -> anyhow::Result<()> {
    let output = Command::cargo_bin("gdaemon")?
        .args(["schema", "apply"])
        .env(
            "GOBBY_EXPECTED_SCHEMA_IDENTITY",
            r#"{"latest_version":999}"#,
        )
        .env(DATABASE_URL_ENV, SECRET_DSN)
        .output()?;
    let stderr = String::from_utf8(output.stderr)?;

    assert!(!output.status.success());
    assert!(stderr.contains("failed to connect"));
    assert!(!stderr.contains("expected schema identity"));
    assert!(!stderr.contains("schema_user"));
    assert!(!stderr.contains("do-not-leak"));
    Ok(())
}

#[test]
fn apply_rejects_malicious_schema_before_connecting() -> anyhow::Result<()> {
    let output = Command::cargo_bin("gdaemon")?
        .args(["schema", "apply", "--schema", "bad\";drop schema public;--"])
        .env(DATABASE_URL_ENV, SECRET_DSN)
        .output()?;
    let stderr = String::from_utf8(output.stderr)?;

    assert!(!output.status.success());
    assert!(stderr.contains("invalid PostgreSQL schema name"));
    assert!(!stderr.contains("failed to connect"));
    assert!(!stderr.contains("do-not-leak"));
    Ok(())
}

#[test]
fn apply_has_no_dsn_argument() -> anyhow::Result<()> {
    let output = Command::cargo_bin("gdaemon")?
        .args([
            "schema",
            "apply",
            "--dsn",
            "postgresql://public@example/gobby",
        ])
        .output()?;
    let stderr = String::from_utf8(output.stderr)?;

    assert!(!output.status.success());
    assert!(stderr.contains("unexpected argument '--dsn'"));
    Ok(())
}

#[test]
fn connection_errors_redact_dsn_credentials() -> anyhow::Result<()> {
    let output = Command::cargo_bin("gdaemon")?
        .args(["schema", "apply"])
        .env(DATABASE_URL_ENV, SECRET_DSN)
        .output()?;
    let stderr = String::from_utf8(output.stderr)?;

    assert!(!output.status.success());
    assert!(stderr.contains(
        "failed to connect to the Gobby PostgreSQL hub at postgresql://127.0.0.1:1/gobby"
    ));
    assert!(!stderr.contains("schema_user"));
    assert!(!stderr.contains("do-not-leak"));
    Ok(())
}

#[test]
fn apply_has_no_destructive_argument() -> anyhow::Result<()> {
    let output = Command::cargo_bin("gdaemon")?
        .args(["schema", "apply", "--destructive"])
        .env(DATABASE_URL_ENV, SECRET_DSN)
        .output()?;
    let stderr = String::from_utf8(output.stderr)?;

    assert!(!output.status.success());
    assert!(
        stderr.contains("unexpected argument '--destructive'"),
        "{stderr}"
    );
    assert!(!stderr.contains("do-not-leak"), "{stderr}");
    Ok(())
}

#[test]
fn schema_help_exposes_plan() -> anyhow::Result<()> {
    let output = Command::cargo_bin("gdaemon")?
        .args(["schema", "--help"])
        .output()?;
    let stdout = String::from_utf8(output.stdout.clone())?;

    assert!(output.status.success(), "{output:?}");
    assert!(stdout.contains("plan"), "{stdout}");
    Ok(())
}

#[test]
fn schema_help_exposes_data_preflight() -> anyhow::Result<()> {
    let output = Command::cargo_bin("gdaemon")?
        .args(["schema", "--help"])
        .output()?;
    let stdout = String::from_utf8(output.stdout)?;
    assert!(output.status.success());
    assert!(stdout.contains("preflight"), "{stdout}");
    Ok(())
}

#[test]
fn plan_has_no_dsn_argument() -> anyhow::Result<()> {
    let output = Command::cargo_bin("gdaemon")?
        .args([
            "schema",
            "plan",
            "--dsn",
            "postgresql://public@example/gobby",
        ])
        .output()?;
    let stderr = String::from_utf8(output.stderr)?;

    assert!(!output.status.success());
    assert!(stderr.contains("unexpected argument '--dsn'"));
    Ok(())
}

#[test]
fn plan_connection_errors_redact_dsn_credentials() -> anyhow::Result<()> {
    let output = Command::cargo_bin("gdaemon")?
        .args(["schema", "plan"])
        .env(DATABASE_URL_ENV, SECRET_DSN)
        .output()?;
    let stderr = String::from_utf8(output.stderr)?;

    assert!(!output.status.success());
    assert!(stderr.contains("failed to connect to the Gobby PostgreSQL hub"));
    assert!(!stderr.contains("schema_user"));
    assert!(!stderr.contains("do-not-leak"));
    Ok(())
}
