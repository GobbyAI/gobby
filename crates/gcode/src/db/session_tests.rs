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
