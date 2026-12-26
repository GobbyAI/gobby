use super::*;
use gobby_core::write_fence::WriteFence;
use postgres::GenericClient;
use std::thread;
use std::time::{Duration, Instant};

const TOKEN: &str = "nightly-fence-fixture";
const CHECK: &str = "SELECT public.gobby_admit_code_index_write($1, $2)";

fn seed_epoch(conn: &mut Client) -> anyhow::Result<()> {
    SchemaRunner::new(conn, "public")?.apply()?;
    conn.execute(
        "INSERT INTO public.deployment_runtime
            (deployment_token, fencing_epoch, grant_signing_secret) VALUES ($1, 4, 'fixture')",
        &[&TOKEN],
    )?;
    Ok(())
}

fn admits(
    conn: &mut impl GenericClient,
    token: Option<&str>,
    epoch: Option<i64>,
) -> anyhow::Result<bool> {
    Ok(conn.query_one(CHECK, &[&token, &epoch])?.try_get(0)?)
}

#[test]
fn code_index_write_fence_is_a_current_epoch_check_without_table_access() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    seed_epoch(&mut client)?;

    let public_can_execute: bool = client
        .query_one(
            "SELECT EXISTS (
                SELECT FROM pg_catalog.pg_proc AS p
                CROSS JOIN LATERAL pg_catalog.aclexplode(
                    COALESCE(p.proacl, pg_catalog.acldefault('f', p.proowner))
                ) AS acl
                WHERE p.oid = 'public.gobby_admit_code_index_write(text,bigint)'::regprocedure
                  AND acl.grantee = 0 AND acl.privilege_type = 'EXECUTE'
            )",
            &[],
        )?
        .get(0);
    assert!(!public_can_execute);
    let owner_can_read_secret: bool = client
        .query_one(
            "SELECT pg_catalog.has_column_privilege(
                p.proowner, 'public.deployment_runtime', 'grant_signing_secret', 'SELECT'
            ) FROM pg_catalog.pg_proc AS p
            WHERE p.oid = 'public.gobby_admit_code_index_write(text,bigint)'::regprocedure",
            &[],
        )?
        .get(0);
    assert!(!owner_can_read_secret);
    client.batch_execute("SET ROLE gobby_daemon_runtime")?;
    let denied = client
        .query(CHECK, &[&TOKEN, &4_i64])
        .expect_err("a role without the function grant cannot call it");
    assert_eq!(denied.code(), Some(&SqlState::INSUFFICIENT_PRIVILEGE));
    client.batch_execute("RESET ROLE")?;

    client.batch_execute("SET ROLE gobby_gcode_capability")?;
    assert!(admits(&mut client, Some(TOKEN), Some(4))?);
    assert!(!admits(&mut client, Some(TOKEN), Some(3))?);
    assert!(!admits(&mut client, Some("unknown"), Some(4))?);
    assert!(!admits(&mut client, None, Some(4))?);
    assert!(!admits(&mut client, Some(TOKEN), None)?);
    {
        let mut snapshot = client
            .build_transaction()
            .isolation_level(postgres::IsolationLevel::RepeatableRead)
            .start()?;
        assert!(!admits(&mut snapshot, Some(TOKEN), Some(4))?);
        snapshot.rollback()?;
    }
    let error = client
        .query("SELECT fencing_epoch FROM public.deployment_runtime", &[])
        .expect_err("the capability role still cannot read the epoch table");
    assert_eq!(error.code(), Some(&SqlState::INSUFFICIENT_PRIVILEGE));
    Ok(())
}

#[test]
fn code_index_write_fence_reads_the_epoch_after_the_shared_lock() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    seed_epoch(&mut client)?;

    let url = test_database_url().expect("scratch database has an isolated hub");
    let mut config: Config = url.parse()?;
    config.dbname(&database.name);
    let mut checking = config.connect(NoTls)?;
    checking
        .batch_execute("SET statement_timeout = '6 seconds'; SET ROLE gobby_gcode_capability")?;
    let pid: i32 = checking.query_one("SELECT pg_backend_pid()", &[])?.get(0);
    let key = WriteFence::new(TOKEN, 4).key();
    let mut rotation = client.transaction()?;
    rotation.query_one("SELECT pg_advisory_xact_lock($1)", &[&key])?;
    let check = thread::spawn(move || admits(&mut checking, Some(TOKEN), Some(4)));

    let deadline = Instant::now() + Duration::from_secs(4);
    let waiting = loop {
        let waiting: bool = rotation
            .query_one(
                "SELECT EXISTS (
                    SELECT FROM pg_catalog.pg_locks
                    WHERE pid = $1 AND locktype = 'advisory'
                      AND mode = 'ShareLock' AND NOT granted
                )",
                &[&pid],
            )?
            .get(0);
        if waiting || check.is_finished() || Instant::now() >= deadline {
            break waiting;
        }
    };
    rotation.execute(
        "UPDATE public.deployment_runtime SET fencing_epoch = 5 WHERE deployment_token = $1",
        &[&TOKEN],
    )?;
    rotation.commit()?;
    let result = check.join().expect("join code-index fence check");
    assert!(
        waiting,
        "the code-index fence check did not wait for the daemon's lock: {result:?}"
    );
    assert!(!result?, "the old epoch must refuse after the lock");
    Ok(())
}
