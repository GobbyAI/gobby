use std::collections::BTreeSet;
use std::sync::Mutex;

use anyhow::Result;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use tokio_postgres::NoTls;

use super::*;

const ENABLED: &str = "system_loops.automation.enabled";
const UNREACHABLE: &str = "postgresql://claim-sweep-test:synthetic-password@127.0.0.1:1/x";
const FENCE: &str = "claim-sweep-fixture";
const STALE_TASK: &str = "50000000-0000-4000-8000-000000000001";
const LIVE_TASK: &str = "50000000-0000-4000-8000-000000000002";
const LIVE_OWNER: &str = "40000000-0000-4000-8000-000000000002";

fn capture(value: Value) -> AttemptContext {
    AttemptContext {
        epoch: ConfigEpoch {
            revision: 1,
            active_values: Arc::new(Map::from_iter([(ENABLED.to_owned(), value)])),
        },
        utc_anchor: std::time::SystemTime::now(),
    }
}

async fn run_unreachable(value: Option<Value>) -> Result<NativeOutcome> {
    let home = tempfile::tempdir()?;
    let attempt = value.map(capture);
    let native = step(&NativeContext {
        database_url: UNREACHABLE,
        home: home.path(),
        fence: None,
        family: None,
        native_families: None,
        clock: None,
    })?;
    let (_stop, stopped) = watch::channel(false);
    Ok(native
        .run_attempt(NativeStop(stopped), attempt.as_ref())
        .await)
}

#[tokio::test]
async fn disabled_claim_sweep_needs_no_database() -> Result<()> {
    assert_eq!(
        run_unreachable(Some(json!(false))).await?,
        NativeOutcome {
            ok: true,
            error: None,
            next_delay: None,
            count: None,
        }
    );
    Ok(())
}

#[tokio::test]
async fn enabled_claim_sweep_reports_database_failure_without_credentials() -> Result<()> {
    let outcome = run_unreachable(Some(json!(true))).await?;
    assert!(!outcome.ok);
    assert_eq!(outcome.count, None);
    let error = outcome.error.expect("enabled sweep reports the failure");
    assert!(!error.is_empty());
    assert!(!error.contains("synthetic-password"));
    Ok(())
}

#[tokio::test]
async fn claim_sweep_defaults_enabled_without_config_epoch() -> Result<()> {
    let outcome = run_unreachable(None).await?;
    assert!(!outcome.ok);
    assert_eq!(outcome.count, None);
    assert!(outcome.error.is_some_and(|error| !error.is_empty()));
    Ok(())
}

#[tokio::test]
async fn nonboolean_claim_sweep_setting_skips_release() -> Result<()> {
    assert_eq!(
        run_unreachable(Some(json!("false"))).await?,
        NativeOutcome {
            ok: true,
            error: None,
            next_delay: None,
            count: None,
        }
    );
    Ok(())
}

/// A context over the unreachable database whose lease family set is `families`.
fn guard_context<'a>(
    home: &'a std::path::Path,
    families: Option<&'a BTreeSet<&'static str>>,
) -> NativeContext<'a> {
    NativeContext {
        database_url: UNREACHABLE,
        home,
        fence: None,
        family: None,
        native_families: families,
        clock: None,
    }
}

fn families(names: &[&'static str]) -> BTreeSet<&'static str> {
    names.iter().copied().collect()
}

#[test]
fn r29_guard_is_on_when_the_recovery_cut_is_active_and_agents_run_native() -> Result<()> {
    // The guard has no binding input: whether run recovery bound cannot turn it off.
    let home = tempfile::tempdir()?;
    let native = families(&[RUN_RECOVERY_FAMILY, "tasks"]);
    let step = build(&guard_context(home.path(), Some(&native)), true);
    assert_eq!(step.guard, RunSessionGuard::On);
    Ok(())
}

fn recovery_entry(active: crate::periodic::natives::CutPredicate) -> NativeEntry {
    NativeEntry::existing(
        "agent-monitor",
        "terminal-run-sessions",
        Some(RUN_RECOVERY_FAMILY),
        false,
        crate::periodic::run_recovery::step,
    )
    .cut(RUN_RECOVERY_CUT, active)
}

fn answers_true(_id: &str, _context: &NativeContext<'_>) -> bool {
    true
}

fn answers_false(_id: &str, _context: &NativeContext<'_>) -> bool {
    false
}

#[test]
fn r50_the_guard_follows_the_run_recovery_entrys_own_cut_predicate() -> Result<()> {
    let home = tempfile::tempdir()?;
    let native = families(&[RUN_RECOVERY_FAMILY, "tasks"]);
    let context = guard_context(home.path(), Some(&native));
    let guard_for =
        |entries: &[NativeEntry]| build(&context, recovery_cut_active(&context, entries)).guard;
    assert_eq!(
        guard_for(&[recovery_entry(answers_true)]),
        RunSessionGuard::On,
        "an entry whose predicate answers true turns the guard on"
    );
    assert_eq!(
        guard_for(&[recovery_entry(answers_false)]),
        RunSessionGuard::Off,
        "an entry whose predicate answers false leaves it off"
    );
    assert_eq!(
        guard_for(&[]),
        RunSessionGuard::Off,
        "no entry leaves it off"
    );
    let registered = crate::periodic::natives::NATIVE_STEPS
        .iter()
        .find(|entry| entry.group == "agent-monitor" && entry.step == "terminal-run-sessions")
        .expect("run recovery is registered");
    let cut = registered.cut.expect("run recovery declares its cut");
    assert_eq!(
        (cut.id, registered.family, registered.hub_only),
        (RUN_RECOVERY_CUT, Some(RUN_RECOVERY_FAMILY), false),
        "the registered entry"
    );
    assert_eq!(
        recovery_cut_active(&context, crate::periodic::natives::NATIVE_STEPS),
        (cut.active)(RUN_RECOVERY_CUT, &context),
        "production asks the registered entry's own predicate"
    );
    Ok(())
}

#[test]
fn r46_guard_is_on_when_the_recovery_cut_is_active_and_the_lease_has_no_family_set() -> Result<()> {
    // Fails closed: a lease that supplies no family set cannot show that agents run elsewhere.
    let home = tempfile::tempdir()?;
    let step = build(&guard_context(home.path(), None), true);
    assert_eq!(step.guard, RunSessionGuard::On);
    Ok(())
}

#[test]
fn guard_is_off_while_the_recovery_cut_is_inactive_whatever_the_family_set() -> Result<()> {
    let home = tempfile::tempdir()?;
    let native = families(&[RUN_RECOVERY_FAMILY]);
    for set in [None, Some(&native)] {
        let step = build(&guard_context(home.path(), set), false);
        assert_eq!(
            step.guard,
            RunSessionGuard::Off,
            "dormant recovery keeps today's sweep (set {set:?})"
        );
    }
    Ok(())
}

#[test]
fn guard_is_off_when_the_family_set_says_agents_do_not_run_native() -> Result<()> {
    let home = tempfile::tempdir()?;
    let native = families(&["tasks"]);
    let step = build(&guard_context(home.path(), Some(&native)), true);
    assert_eq!(step.guard, RunSessionGuard::Off);
    Ok(())
}

#[test]
fn r47_a_step_rebuilt_from_another_family_set_follows_the_new_set() -> Result<()> {
    let home = tempfile::tempdir()?;
    let with_agents = families(&[RUN_RECOVERY_FAMILY, "tasks"]);
    let without_agents = families(&["tasks"]);
    let first = build(&guard_context(home.path(), Some(&with_agents)), true);
    let rebuilt = build(&guard_context(home.path(), Some(&without_agents)), true);
    assert_eq!(
        (first.guard, rebuilt.guard),
        (RunSessionGuard::On, RunSessionGuard::Off),
        "each build reads the set of the context it is built from"
    );
    let rebuilt_again = build(&guard_context(home.path(), Some(&with_agents)), true);
    assert_eq!(rebuilt_again.guard, RunSessionGuard::On);
    Ok(())
}

#[test]
fn rxy_a_step_built_from_lease_x_keeps_x_guard_after_lease_y_builds() -> Result<()> {
    // 23402: a step built from lease X's context cannot carry lease Y's set.
    let home = tempfile::tempdir()?;
    let lease_x = families(&[RUN_RECOVERY_FAMILY]);
    let lease_y = families(&[]);
    let step_x = build(&guard_context(home.path(), Some(&lease_x)), true);
    let step_y = build(&guard_context(home.path(), Some(&lease_y)), true);
    drop(lease_y);
    assert_eq!(
        (step_x.guard, step_y.guard),
        (RunSessionGuard::On, RunSessionGuard::Off),
        "X's step keeps the guard X's set gave it"
    );
    Ok(())
}

#[test]
#[allow(clippy::print_stderr)]
fn enabled_claim_sweep_releases_stale_and_keeps_live_claim() -> Result<()> {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => {
            eprintln!("skipped: DATABASE_URL is not set");
            return Ok(());
        }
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
    let home = tempfile::tempdir()?;
    let attempt = capture(json!(true));
    let fence = WriteFence::new(FENCE, 1);
    let result: Result<()> = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let (client, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
            let connection = tokio::spawn(connection);
            client.execute(
                "INSERT INTO deployment_runtime(deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ($1, 1, 'fixture')", &[&FENCE]
            ).await?;
            client.batch_execute(
                "WITH owner AS (INSERT INTO users (id, email, name, password_hash)
                    VALUES (gen_random_uuid(), 'claim-sweep@example.invalid', 'sweep fixture', 'unused') RETURNING id)
                 INSERT INTO machines (id, owner_user_id) SELECT '30000000-0000-4000-8000-000000000001', id FROM owner;
                 INSERT INTO projects (id, name) VALUES ('10000000-0000-4000-8000-000000000001', 'sweep fixture');
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
                 VALUES ('40000000-0000-4000-8000-000000000001', 'stale', '30000000-0000-4000-8000-000000000001', 'claude', '10000000-0000-4000-8000-000000000001', 1, 'expired'),
                        ('40000000-0000-4000-8000-000000000002', 'live', '30000000-0000-4000-8000-000000000001', 'claude', '10000000-0000-4000-8000-000000000001', 2, 'active');
                 INSERT INTO tasks (id, project_id, title, seq_num, path_cache, claimed_by_session_id)
                 VALUES ('50000000-0000-4000-8000-000000000001', '10000000-0000-4000-8000-000000000001', 'stale claim', 1, '1', '40000000-0000-4000-8000-000000000001'),
                        ('50000000-0000-4000-8000-000000000002', '10000000-0000-4000-8000-000000000001', 'live claim', 2, '2', '40000000-0000-4000-8000-000000000002');"
            ).await?;
            let native = step(&NativeContext {
                database_url: database.url(),
                home: home.path(),
                fence: Some(&fence),
                family: None,
                native_families: None,
                clock: None,
            })?;
            let (_stop, stopped) = watch::channel(false);
            let outcome = native.run_attempt(NativeStop(stopped), Some(&attempt)).await;
            assert!(outcome.ok, "claim sweep failed: {:?}", outcome.error);
            assert_eq!(outcome.error, None);
            assert_eq!(outcome.next_delay, None);
            let stale: Option<String> = client.query_one(
                "SELECT claimed_by_session_id::text FROM tasks WHERE id=$1::text::uuid", &[&STALE_TASK],
            ).await?.get(0);
            let live: Option<String> = client.query_one(
                "SELECT claimed_by_session_id::text FROM tasks WHERE id=$1::text::uuid", &[&LIVE_TASK],
            ).await?.get(0);
            assert_eq!(stale, None);
            assert_eq!(live.as_deref(), Some(LIVE_OWNER));
            assert_eq!(outcome.count, Some(1));
            drop(native);
            drop(client);
            connection.await??;
            Ok(())
        });
    database.teardown()?;
    result
}

const HELD_WARNING: &str = "Task claim held until its agent is proven gone";
const HELD_TASK: &str = "50000000-0000-4000-8000-000000000003";
const HELD_SESSION: &str = "40000000-0000-4000-8000-000000000003";
/// The attempt's UTC anchor: two hours after the held session's last update.
const ANCHOR_SECONDS: u64 = 1_796_644_800;

/// Every warn event logged on this thread, rendered with all of its fields.
#[derive(Clone, Default)]
struct WarnMessages(Arc<Mutex<Vec<String>>>);

struct MessageField(String);

impl tracing::field::Visit for MessageField {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.push_str(&format!("{}={value:?};", field.name()));
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for WarnMessages {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if *event.metadata().level() != tracing::Level::WARN {
            return;
        }
        let mut message = MessageField(String::new());
        event.record(&mut message);
        self.0.lock().unwrap().push(message.0);
    }
}

#[test]
fn r29_guarded_step_keeps_an_agent_runs_claim_and_warns_once() -> Result<()> {
    use tracing_subscriber::layer::SubscriberExt as _;

    // A missing hub fails this row; it never skips.
    let url = database_url_for_tests()?;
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
    // The credential the sweep actually connects with, for the no-credential oracle.
    let sweep_url = database.url().to_owned();
    let sweep_password = sweep_url
        .parse::<tokio_postgres::Config>()?
        .get_password()
        .map(|password| String::from_utf8_lossy(password).into_owned())
        .filter(|password| !password.is_empty())
        .ok_or_else(|| anyhow::anyhow!("the test database URL carries no password"))?;
    let warnings = WarnMessages::default();
    let _subscriber = tracing::subscriber::set_default(
        tracing_subscriber::Registry::default().with(warnings.clone()),
    );
    let home = tempfile::tempdir()?;
    let attempt = AttemptContext {
        utc_anchor: std::time::UNIX_EPOCH + std::time::Duration::from_secs(ANCHOR_SECONDS),
        ..capture(json!(true))
    };
    let fence = WriteFence::new(FENCE, 1);
    let native_set = families(&[RUN_RECOVERY_FAMILY, "tasks"]);
    let result: Result<()> = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let (client, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
            let connection = tokio::spawn(connection);
            client.execute(
                "INSERT INTO deployment_runtime(deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ($1, 1, 'fixture')", &[&FENCE]
            ).await?;
            // The held session expired two hours before the anchor and is the child of a
            // failed run, so only the guard keeps its claim.
            client.batch_execute(
                "WITH owner AS (INSERT INTO users (id, email, name, password_hash)
                    VALUES (gen_random_uuid(), 'claim-sweep-guard@example.invalid', 'sweep fixture', 'unused') RETURNING id)
                 INSERT INTO machines (id, owner_user_id) SELECT '30000000-0000-4000-8000-000000000001', id FROM owner;
                 INSERT INTO projects (id, name) VALUES ('10000000-0000-4000-8000-000000000001', 'sweep fixture');
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status, updated_at)
                 VALUES ('40000000-0000-4000-8000-000000000009', 'parent', '30000000-0000-4000-8000-000000000001', 'claude', '10000000-0000-4000-8000-000000000001', 9, 'active', TIMESTAMPTZ '2026-12-07 11:50:00+00'),
                        ('40000000-0000-4000-8000-000000000003', 'held', '30000000-0000-4000-8000-000000000001', 'claude', '10000000-0000-4000-8000-000000000001', 3, 'expired', TIMESTAMPTZ '2026-12-07 10:00:00+00');
                 INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider, status, prompt)
                 VALUES ('60000000-0000-4000-8000-000000000003', '30000000-0000-4000-8000-000000000001', '40000000-0000-4000-8000-000000000009', '40000000-0000-4000-8000-000000000003', 'claude', 'failed', 'fixture');
                 INSERT INTO tasks (id, project_id, title, seq_num, path_cache, claimed_by_session_id, created_at, updated_at)
                 VALUES ('50000000-0000-4000-8000-000000000003', '10000000-0000-4000-8000-000000000001', 'held claim', 3, '3', '40000000-0000-4000-8000-000000000003', TIMESTAMPTZ '2026-01-01 00:00:00+00', TIMESTAMPTZ '2026-01-01 00:00:00+00');"
            ).await?;
            let native = build(
                &NativeContext {
                    database_url: database.url(),
                    home: home.path(),
                    fence: Some(&fence),
                    family: None,
                    native_families: Some(&native_set),
                    clock: None,
                },
                true,
            );
            for _ in 0..2 {
                let (_stop, stopped) = watch::channel(false);
                let outcome = native.run_attempt(NativeStop(stopped), Some(&attempt)).await;
                assert!(outcome.ok, "claim sweep failed: {:?}", outcome.error);
                assert_eq!(outcome.count, Some(0), "the guarded sweep releases nothing");
            }
            let held: Option<String> = client.query_one(
                "SELECT claimed_by_session_id::text FROM tasks WHERE id=$1::text::uuid", &[&HELD_TASK],
            ).await?.get(0);
            assert_eq!(held.as_deref(), Some(HELD_SESSION), "the run's claim stays");
            drop(native);
            drop(client);
            connection.await??;
            Ok(())
        });
    database.teardown()?;
    result?;
    let all_warnings: Vec<String> = warnings.0.lock().unwrap().clone();
    let held_warnings: Vec<&String> = all_warnings
        .iter()
        .filter(|message| message.contains(HELD_WARNING))
        .collect();
    assert_eq!(
        held_warnings.len(),
        1,
        "one warning for the held claim over two sweeps"
    );
    assert!(
        held_warnings
            .iter()
            .all(|message| message.contains(HELD_TASK)),
        "the warning names the held task"
    );
    // Checked in every field of every warning, without printing the events.
    assert!(
        all_warnings
            .iter()
            .all(|message| !message.contains(&sweep_url) && !message.contains(&sweep_password)),
        "no warning carries the sweep's database URL or password"
    );
    Ok(())
}
