use super::*;
use crate::periodic::registry::AttemptContext;
use anyhow::{Result, ensure};
use gobby_core::family::ConfigEpoch;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::write_fence::WriteFence;
use gobby_test_support::database::start_run_database;
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use serde_json::json;

const GROUP: &str = "tool-result-cleanup";
const TOKEN: &str = "0123456789abcdef";

fn entry() -> &'static NativeEntry {
    let mut entries = NATIVE_STEPS.iter().filter(|entry| entry.group == GROUP);
    let entry = entries
        .next()
        .expect("native tool-result expiry registration");
    assert!(entries.next().is_none(), "one expiry owner");
    entry
}

#[test]
fn tool_result_cleanup_uses_the_existing_daily_hub_slot() {
    let groups = crate::periodic::steps::groups();
    let row = groups.iter().find(|row| row.group == GROUP).unwrap();
    assert_eq!(row.cadence.first_run, Duration::from_secs(18_000));
    assert_eq!(row.cadence.next, Duration::from_secs(86_400));
    assert!(row.hub_only);
    let entry = entry();
    assert_eq!(entry.step, GROUP);
    assert!(entry.hub_only);
    assert!(entry.cut.is_some());
}

#[test]
fn tool_result_cleanup_prunes_expired_rows_and_their_chunks() -> Result<()> {
    let entry = entry();
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let database = start_run_database(&guard)?;
    let mut admin = connect_readwrite_without_grant(database.url())?;
    admin.batch_execute(
        "CREATE TABLE tool_results (id integer PRIMARY KEY, created_at timestamptz NOT NULL);
         CREATE TABLE tool_result_chunks (result_id integer REFERENCES tool_results(id) ON DELETE CASCADE);
         CREATE TABLE deployment_runtime (deployment_token text PRIMARY KEY, fencing_epoch bigint NOT NULL);
         GRANT SELECT, DELETE ON tool_results TO gobby_daemon_runtime;
         GRANT SELECT ON deployment_runtime TO gobby_daemon_runtime;
         INSERT INTO tool_results VALUES (1, now() - interval '4 days'), (2, now() - interval '2 days');
         INSERT INTO tool_result_chunks VALUES (1), (2);",
    )?;
    admin.execute("INSERT INTO deployment_runtime VALUES ($1, 1)", &[&TOKEN])?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let home = tempfile::tempdir()?;
        let fence = WriteFence::new(TOKEN, 1);
        let pool =
            Arc::new(crate::native_pools::build_serve(database.url())?.with_fence(fence.clone()));
        let family = construct::family(home.path(), false, Some(pool));
        let context = NativeContext {
            database_url: database.url(),
            home: home.path(),
            fence: Some(&fence),
            family: Some(&family),
            native_families: None,
            clock: None,
        };
        let attempt = AttemptContext {
            epoch: ConfigEpoch {
                revision: 1,
                active_values: Arc::new(
                    [("tool_result_offload.retention_days".to_owned(), json!(3))]
                        .into_iter()
                        .collect(),
                ),
            },
            utc_anchor: std::time::SystemTime::now(),
        };
        let step = (entry.construct)(&context)?;
        let (_sender, stop) = tokio::sync::watch::channel(false);
        let outcome = step.run_attempt(NativeStop(stop), Some(&attempt)).await;
        assert!(outcome.ok, "{outcome:?}");
        Ok::<_, anyhow::Error>(())
    })?;
    let rows: Vec<i32> = admin
        .query("SELECT id FROM tool_results ORDER BY id", &[])?
        .iter()
        .map(|row| row.get(0))
        .collect();
    let chunks: Vec<i32> = admin
        .query(
            "SELECT result_id FROM tool_result_chunks ORDER BY result_id",
            &[],
        )?
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(rows, [2]);
    assert_eq!(chunks, [2]);
    drop(admin);
    database.teardown()?;
    Ok(())
}
