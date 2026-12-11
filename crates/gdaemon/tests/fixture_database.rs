use std::sync::Barrier;
use std::thread;

use anyhow::{Result, ensure};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database, start_run_database};
use gobby_test_support::hub_guard::{
    DbUrlError, HARNESS_DATABASE_PREFIX, HubGuard, check_test_hub, database_url_for_tests,
};

pub(crate) fn migrated_database(guard: &HubGuard) -> Result<RunDatabase> {
    let identity = schema_identity();
    Ok(start_migrated_run_database(
        guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?)
}

pub(crate) fn ready_database() -> Option<RunDatabase> {
    with_test_hub(migrated_database)
}

pub(crate) fn empty_database() -> Option<RunDatabase> {
    with_test_hub(|guard| Ok(start_run_database(guard)?))
}

fn with_test_hub(open: impl FnOnce(&HubGuard) -> Result<RunDatabase>) -> Option<RunDatabase> {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => {
            eprintln!("skipped: DATABASE_URL is not set");
            return None;
        }
        Err(error) => panic!("{error}"),
    };
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("DATABASE_URL names the isolated test hub");
    Some(open(&guard).expect("start an isolated run database"))
}

#[test]
fn ready_databases_bootstrap_concurrently_without_the_catalog_lock() -> Result<()> {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => {
            eprintln!("skipped: DATABASE_URL is not set");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    // Check the warm path, so an empty hub can legitimately initialize its template once.
    migrated_database(&guard)?.teardown()?;

    let mut observer = connect_readwrite_without_grant(&url)?;
    let prefix = format!("{HARNESS_DATABASE_PREFIX}{}_", std::process::id());
    let locking = observer.prepare(
        "SELECT EXISTS (SELECT 1 FROM pg_locks l JOIN pg_stat_activity a USING (pid) \
         WHERE l.locktype = 'relation' AND l.relation = 'pg_catalog.pg_authid'::regclass \
           AND l.mode = 'ShareRowExclusiveLock' AND starts_with(a.datname::text, $1))",
    )?;
    let start = Barrier::new(3);
    let (used_catalog_lock, runs) = thread::scope(|scope| -> Result<_> {
        let bootstrap = || {
            start.wait();
            migrated_database(&guard)
        };
        let first = scope.spawn(bootstrap);
        let second = scope.spawn(bootstrap);
        start.wait();
        let mut used_catalog_lock = false;
        while !first.is_finished() || !second.is_finished() {
            if observer.query_one(&locking, &[&prefix])?.get(0) {
                used_catalog_lock = true;
                break;
            }
            thread::yield_now();
        }
        let first = first.join().expect("first fixture bootstrap panicked")?;
        let second = second.join().expect("second fixture bootstrap panicked")?;
        Ok((used_catalog_lock, [first, second]))
    })?;

    ensure!(
        runs[0].name() != runs[1].name(),
        "fixtures must be isolated"
    );
    let identity = schema_identity();
    let template = format!(
        "gobby_tpl_p{}_{}",
        identity.runner_protocol_version,
        &identity.root_hash[..40]
    );
    let metadata = observer.prepare(
        "SELECT ARRAY(SELECT acl::text FROM aclexplode(d.datacl) AS acl ORDER BY acl::text), \
                ARRAY(SELECT ROW(s.setrole, s.setconfig)::text FROM pg_db_role_setting s \
                      WHERE s.setdatabase = d.oid ORDER BY s.setrole) \
         FROM pg_database d WHERE d.datname = $1",
    )?;
    let template_metadata = observer.query_one(&metadata, &[&template])?;
    for run in runs {
        let mut client = connect_readwrite_without_grant(run.url())?;
        let version = SchemaRunner::new(&mut client, "public")?.current_version()?;
        assert_eq!(version, identity.latest_asset.version);
        let clone_metadata = observer.query_one(&metadata, &[&run.name()])?;
        assert_eq!(
            clone_metadata.get::<_, Vec<String>>(0),
            template_metadata.get::<_, Vec<String>>(0),
            "the clone must preserve database privileges"
        );
        assert_eq!(
            clone_metadata.get::<_, Vec<String>>(1),
            template_metadata.get::<_, Vec<String>>(1),
            "the clone must preserve database settings"
        );
    }
    ensure!(
        !used_catalog_lock,
        "fixture bootstrap used the pg_authid lock"
    );
    Ok(())
}
