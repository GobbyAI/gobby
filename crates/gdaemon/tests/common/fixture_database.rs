use anyhow::Result;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database, start_run_database};
use gobby_test_support::hub_guard::{DbUrlError, HubGuard, check_test_hub, database_url_for_tests};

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
