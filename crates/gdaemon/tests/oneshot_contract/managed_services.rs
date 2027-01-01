//! The client and daemon must use the selected bootstrap for managed installation.

use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::Path;
use std::time::Duration;

use assert_cmd::Command;
use gobby_client::command::install_assets::install_required_stack;
use gobby_client::command::operator_dispatch::OperatorContext;
use gobby_core::bootstrap::BOOTSTRAP_PATH_ENV;

const DEFAULT_DSN: &str = "postgresql://example:default-fixture@127.0.0.1:1/default";

fn write_fixture(path: &Path, contents: &str, mode: u32) -> anyhow::Result<()> {
    fs::write(path, contents)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

fn write_local_bootstrap(path: &Path, home: &Path, dsn: &str) -> anyhow::Result<()> {
    write_fixture(
        path,
        &format!("files_home: {}\ndatabase_url: {dsn}\n", home.display()),
        0o600,
    )
}

#[tokio::test]
async fn client_preflight_refuses_selected_remote_bootstrap() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let home = root.path().canonicalize()?;
    let bin = home.join("bin");
    fs::create_dir(&bin)?;
    write_local_bootstrap(&home.join("bootstrap.yaml"), &home, DEFAULT_DSN)?;
    let selected = home.join("selected.yaml");
    write_fixture(
        &selected,
        "datastore_mode: remote\nhub_daemon_url: https://hub.example.test:60887\n",
        0o600,
    )?;
    write_fixture(
        &bin.join("docker"),
        "#!/bin/sh\n: > \"$GOBBY_HOME/docker-called\"\nexit 91\n",
        0o700,
    )?;
    symlink(env!("CARGO_BIN_EXE_gdaemon"), bin.join("native-gdaemon"))?;
    // Keep real Docker off PATH and preserve only the client's bootstrap selection.
    write_fixture(
        &bin.join("gdaemon"),
        r#"#!/bin/sh
cd "$GOBBY_HOME" || exit 92
exec /usr/bin/env -i HOME="$GOBBY_HOME" GOBBY_HOME="$GOBBY_HOME" PATH="$GOBBY_HOME/bin" \
    GOBBY_TEST_PROTECT=1 GOBBY_TEST_ALLOW_DOCKER=1 GOBBY_BOOTSTRAP_PATH="$GOBBY_BOOTSTRAP_PATH" \
    "$GOBBY_HOME/bin/native-gdaemon" "$@" 2> "$GOBBY_HOME/preflight-error"
"#,
        0o700,
    )?;
    let context = OperatorContext {
        cwd: home.clone(),
        gobby_home: home.clone(),
        config_path: Some(selected),
        bin_dir: bin,
        search_path: None,
        session: None,
        daemon_url: None,
        cargo_target_dir: None,
    };

    let output = install_required_stack(&context, false).await;
    let stderr = fs::read_to_string(home.join("preflight-error"))?;
    assert_eq!(output.exit, 1, "{stderr}");
    assert!(
        stderr.contains("Managed datastore installation runs on the local hub"),
        "{stderr}"
    );
    assert!(!home.join("docker-called").exists());
    assert!(!home.join("services").exists());
    Ok(())
}

#[test]
fn restart_policy_masks_the_selected_bootstrap_dsn_and_password() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let home = root.path().canonicalize()?;
    let bin = home.join("bin");
    let services = home.join("services");
    fs::create_dir(&bin)?;
    fs::create_dir(&services)?;
    write_local_bootstrap(&home.join("bootstrap.yaml"), &home, DEFAULT_DSN)?;
    let selected = home.join("selected.yaml");
    let selected_password = "selected-fixture";
    let selected_dsn = format!("postgresql://example:{selected_password}@127.0.0.1:2/selected");
    write_local_bootstrap(&selected, &home, &selected_dsn)?;
    write_fixture(
        &services.join("docker-compose.services.yml"),
        "services:\n  postgres:\n    restart: unless-stopped\n  qdrant:\n    restart: unless-stopped\n  falkordb:\n    restart: unless-stopped\n",
        0o600,
    )?;
    write_fixture(
        &bin.join("docker"),
        &format!(
            "#!/bin/sh\ntest \"$1\" = update || exit 91\nprintf '%s\\n' 'endpoint {selected_dsn}' 'credential {selected_password}' >&2\nexit 19\n"
        ),
        0o700,
    )?;

    let output = Command::new(env!("CARGO_BIN_EXE_gdaemon"))
        .args(["managed-services", "restart-policy", "no", "--assets"])
        .arg(&services)
        .current_dir(&home)
        .env_clear()
        .env("HOME", &home)
        .env("GOBBY_HOME", &home)
        .env("PATH", &bin)
        .env("GOBBY_TEST_PROTECT", "1")
        .env("GOBBY_TEST_ALLOW_DOCKER", "1")
        .env(BOOTSTRAP_PATH_ENV, &selected)
        .timeout(Duration::from_secs(10))
        .output()?;
    let stderr = String::from_utf8(output.stderr)?;
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("Docker update exited with status 19"),
        "{stderr}"
    );
    assert!(!stderr.contains(&selected_dsn));
    assert!(!stderr.contains(selected_password));
    assert!(
        stderr.contains("endpoint <redacted database url>"),
        "{stderr}"
    );
    assert!(
        stderr.contains("credential <redacted credential>"),
        "{stderr}"
    );
    Ok(())
}
