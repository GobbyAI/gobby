use postgres::Client;

fn jit(conn: &mut Client) -> String {
    conn.query_one("SHOW jit", &[]).expect("show jit").get(0)
}

/// A worktree's visible-files plan is costed past `jit_above_cost`, and the hub's LLVM JIT
/// can fail on it (`failed to look up symbol "evalexpr_…"`), so no gcode session uses JIT.
#[test]
#[serial_test::serial(serial_db)]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires a PostgreSQL test database URL"
)]
fn gcode_connections_run_without_jit() {
    let database_url = crate::test_env::postgres_test_database_url("connection settings tests");
    let mut readwrite = super::connect_readwrite(&database_url).expect("connect read-write");
    let mut readonly = super::connect_readonly(&database_url).expect("connect read-only");

    assert_eq!(jit(&mut readwrite), "off", "read-write connection");
    assert_eq!(jit(&mut readonly), "off", "read-only connection");
}

#[test]
#[serial_test::serial(serial_db)]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires a PostgreSQL test database URL"
)]
fn inherited_write_fence_refuses_the_old_epoch_before_writing() -> anyhow::Result<()> {
    let database_url = crate::test_env::postgres_test_database_url("inherited write fence");
    let mut conn = super::connect_readwrite(&database_url)?;
    let token = uuid::Uuid::new_v4().to_string();
    conn.execute(
        "INSERT INTO public.deployment_runtime
            (deployment_token, fencing_epoch, grant_signing_secret) VALUES ($1, 1, 'fixture')",
        &[&token],
    )?;
    let lease = super::IndexLease::for_child(gobby_core::write_fence::WriteFence::new(&token, 1));
    conn.batch_execute("SET ROLE gobby_gcode_capability")?;
    let current = lease.admit(&mut conn);
    conn.batch_execute("RESET ROLE")?;
    conn.execute(
        "UPDATE public.deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
        &[&token],
    )?;
    conn.batch_execute("SET ROLE gobby_gcode_capability")?;
    let stale = super::write_index(&mut conn, Some(&lease), |_| Ok(()));
    conn.batch_execute("RESET ROLE")?;
    conn.execute(
        "DELETE FROM public.deployment_runtime WHERE deployment_token = $1",
        &[&token],
    )?;
    assert!(
        current.is_ok(),
        "the inherited current epoch must be admitted"
    );
    assert_eq!(
        stale
            .expect_err("the write callback must not run for a stale child")
            .to_string(),
        "code index write fence refused"
    );
    Ok(())
}
