use super::FrontDoorState;
use crate::lifecycle::{worker_handshake::RunnerMode, worker_ops::WorkerOps};
use crate::serve::run_form_with_runner;
use crate::startup::{StartForm, readiness::ProductionProbes};
use gobby_core::family::{FamilyContext, lifecycle::HookError};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::{
    database::start_migrated_run_database,
    hub_guard::{DbUrlError, check_test_hub, database_url_for_tests},
    ports::daemon_ports,
};
use std::{net::TcpListener, process::Command};

const NAME: &str = "fixture_worker_ops";
pub(super) const CHILD: &str = "GOBBY_TEST_PREBIND_WORKER_OPS_CHILD";
const PRESENT: &str = "typed WorkerOps reached the family before bind";
const MISSING: &str = "WorkerOps missing from typed family extensions";

pub(super) struct WorkerOpsProbe;

impl RouteFamily<FrontDoorState> for WorkerOpsProbe {
    fn name(&self) -> &'static str {
        NAME
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> axum::Router<FrontDoorState> {
        axum::Router::new()
    }

    fn start<'a>(&'a self, ctx: &'a FamilyContext) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async {
            let message = if ctx.extension::<WorkerOps>().is_some() {
                PRESENT
            } else {
                MISSING
            };
            // End the real startup before listener binding or worker creation.
            Err(HookError::Fatal {
                message: message.into(),
                relaunch_could_clear: true,
            })
        })
    }
}

#[test]
fn native_family_sees_worker_ops_before_bind() -> anyhow::Result<()> {
    if std::env::var_os(CHILD).is_some() {
        let error =
            run_form_with_runner(StartForm::Worker, RunnerMode::Rust, ProductionProbes::new)
                .expect_err("the start hook stops startup before binding");
        assert_eq!(
            error.to_string(),
            format!("family {NAME} failed to start: {PRESENT}")
        );
        println!("{PRESENT}");
        return Ok(());
    }

    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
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
    // Readiness must read the migrated store. This fixture needs no external services.
    connect_readwrite_without_grant(database.url())?.execute(
        "INSERT INTO config_store (key, value) VALUES ($1, $2) \
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
        &[&"test_mode", &"true"],
    )?;
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let ports = daemon_ports(20)?.expect("free daemon ports");
    // Prevent startup from reaching worker creation if the probe is never selected.
    let _blocked_http = TcpListener::bind(("127.0.0.1", ports.http))?;
    std::fs::write(
        root.join("machine_id"),
        "31000000-0000-4000-8000-0000000000c2",
    )?;
    let bootstrap = serde_json::json!({
        "hub_backend": "postgres",
        "database_url": database.url(),
        "daemon_port": ports.http,
        "websocket_port": ports.websocket,
        "bind_host": "127.0.0.1",
        "datastore_mode": "local",
        "front_door": { "enabled": true, "routes": { (NAME): "native" } }
    });
    std::fs::write(root.join("bootstrap.yaml"), bootstrap.to_string())?;

    let (_, module) = module_path!().split_once("::").expect("module under crate");
    let child_test = format!("{module}::native_family_sees_worker_ops_before_bind");
    let output = Command::new(std::env::current_exe()?)
        .args(["--exact", &child_test, "--nocapture"])
        .env_clear()
        .env(CHILD, "1")
        .env("GOBBY_HOME", root)
        .env("HOME", root)
        .env("TMPDIR", root)
        .env("PATH", "/usr/bin:/bin")
        .env("GOBBY_TEST_PROTECT", "1")
        .current_dir(root)
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.lines().any(|line| line == PRESENT),
        "pre-bind fixture failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}
