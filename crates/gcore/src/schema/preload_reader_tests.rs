//! The preload settings reader (#26874): a fixed definer read of
//! `shared_preload_libraries` that only the daemon runtime role may call, owned by a role
//! that holds `pg_read_all_settings` and nothing else.

use postgres::Client;

use super::assets::MIGRATIONS;
use super::runner::SchemaRunner;
use super::runner_tests::{DATABASE_TEST_LOCK, scratch_database};

const READER: &str = "gobby_settings_reader";
const FUNCTION: &str = "public.gobby_shared_preload_libraries()";
const REFUSAL: &str = "gobby_settings_reader exists";

/// The function's oid, which the reader migration creates.
fn function_oid(client: &mut Client) -> anyhow::Result<u32> {
    let oid: Option<u32> = client
        .query_one("SELECT to_regprocedure($1)::oid", &[&FUNCTION])?
        .get(0);
    Ok(oid.expect("the preload reader function exists"))
}

#[test]
fn the_preload_reader_is_a_fixed_definer_read_for_the_runtime_role_only() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::new(&mut client, "public")?.apply()?;
    let oid = function_oid(&mut client)?;

    let row = client.query_one(
        "SELECT p.pronargs::int, btrim(p.prosrc, E' \\n\\t;'), p.prosecdef, p.proconfig, \
                pg_get_userbyid(p.proowner)::text \
         FROM pg_proc p WHERE p.oid = $1",
        &[&oid],
    )?;
    assert_eq!(row.get::<_, i32>(0), 0, "the reader takes no arguments");
    assert_eq!(
        row.get::<_, String>(1),
        "SELECT current_setting('shared_preload_libraries')",
        "the reader reads one fixed setting"
    );
    assert!(row.get::<_, bool>(2), "the reader is SECURITY DEFINER");
    assert_eq!(
        row.get::<_, Option<Vec<String>>>(3),
        Some(vec!["search_path=pg_catalog, pg_temp".to_owned()]),
        "the reader pins its search_path with pg_temp last"
    );
    assert_eq!(row.get::<_, String>(4), READER, "the reader role owns it");

    let executors: Vec<String> = client
        .query_one(
            "SELECT coalesce(array_agg(executor ORDER BY executor), '{}') \
             FROM (SELECT CASE WHEN a.grantee = 0 THEN 'PUBLIC' \
                          ELSE pg_get_userbyid(a.grantee)::text END AS executor \
                   FROM pg_proc p, aclexplode(p.proacl) a \
                   WHERE p.oid = $1 AND a.privilege_type = 'EXECUTE') executors",
            &[&oid],
        )?
        .get(0);
    assert_eq!(
        executors,
        vec!["gobby_daemon_runtime".to_owned(), READER.to_owned()],
        "only the runtime role (and the owner) may execute it; PUBLIC may not"
    );

    let attributes = client.query_one(
        "SELECT rolcanlogin, rolsuper, rolcreaterole, rolcreatedb, rolreplication, rolbypassrls \
         FROM pg_roles WHERE rolname = $1",
        &[&READER],
    )?;
    for (index, attribute) in [
        "LOGIN",
        "SUPERUSER",
        "CREATEROLE",
        "CREATEDB",
        "REPLICATION",
        "BYPASSRLS",
    ]
    .iter()
    .enumerate()
    {
        assert!(
            !attributes.get::<_, bool>(index),
            "the reader role must not have {attribute}"
        );
    }

    let memberships: Vec<(String, bool, bool, bool)> = client
        .query(
            "SELECT granted.rolname::text, m.admin_option, m.inherit_option, m.set_option \
             FROM pg_auth_members m \
             JOIN pg_roles granted ON granted.oid = m.roleid \
             JOIN pg_roles member ON member.oid = m.member \
             WHERE member.rolname = $1",
            &[&READER],
        )?
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
        .collect();
    assert_eq!(
        memberships,
        vec![("pg_read_all_settings".to_owned(), false, true, false)],
        "the reader role holds pg_read_all_settings, inherited, and nothing else"
    );
    let members: i64 = client
        .query_one(
            "SELECT count(*) FROM pg_auth_members m JOIN pg_roles r ON r.oid = m.roleid \
             WHERE r.rolname = $1",
            &[&READER],
        )?
        .get(0);
    assert_eq!(members, 0, "no role is a member of the reader role");

    let owned: Vec<(String, u32)> = client
        .query(
            "SELECT d.classid::regclass::text, d.objid::oid \
             FROM pg_shdepend d JOIN pg_roles r ON r.oid = d.refobjid \
             WHERE r.rolname = $1 AND d.deptype = 'o' \
               AND d.dbid = (SELECT oid FROM pg_database WHERE datname = current_database())",
            &[&READER],
        )?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    assert_eq!(
        owned,
        vec![("pg_proc".to_owned(), oid)],
        "the reader role owns this one function and nothing else"
    );

    // The runtime role reads the hub's own setting through it.
    let setting: String = client
        .query_one("SELECT current_setting('shared_preload_libraries')", &[])?
        .get(0);
    client.batch_execute("SET ROLE gobby_daemon_runtime")?;
    let read: Result<String, _> = client
        .query_one("SELECT public.gobby_shared_preload_libraries()", &[])
        .map(|row| row.get(0));
    client.batch_execute("RESET ROLE")?;
    assert_eq!(read?, setting, "the runtime role reads the hub's setting");
    Ok(())
}

#[test]
fn the_reader_migration_refuses_a_role_it_did_not_shape() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::new(&mut client, "public")?.apply()?;
    let migration = MIGRATIONS
        .iter()
        .find(|migration| migration.filename.ends_with("_preload_settings_reader.sql"))
        .expect("the preload settings reader migration");

    // Control: over the role it shaped, the migration runs again cleanly, so a refusal
    // below is the role check and nothing else. Every tamper is rolled back, so other
    // sessions on the hub never see it.
    let mut control = client.transaction()?;
    control.batch_execute(migration.sql)?;
    control.rollback()?;

    for (label, tamper) in [
        ("can log in", "ALTER ROLE gobby_settings_reader LOGIN"),
        (
            "can create databases",
            "ALTER ROLE gobby_settings_reader CREATEDB",
        ),
        (
            "can create roles",
            "ALTER ROLE gobby_settings_reader CREATEROLE",
        ),
        ("bypasses RLS", "ALTER ROLE gobby_settings_reader BYPASSRLS"),
        (
            "has a member",
            "GRANT gobby_settings_reader TO gobby_daemon_runtime",
        ),
        (
            "holds another role",
            "GRANT pg_read_server_files TO gobby_settings_reader",
        ),
        (
            "may SET ROLE pg_read_all_settings",
            "GRANT pg_read_all_settings TO gobby_settings_reader WITH SET TRUE",
        ),
        (
            "administers pg_read_all_settings",
            "GRANT pg_read_all_settings TO gobby_settings_reader WITH ADMIN TRUE",
        ),
    ] {
        let mut transaction = client.transaction()?;
        transaction.batch_execute(tamper)?;
        let refusal = transaction
            .batch_execute(migration.sql)
            .expect_err(&format!(
                "the migration accepted a reader role that {label}"
            ));
        let message = refusal
            .as_db_error()
            .map(|error| error.message().to_owned())
            .unwrap_or_default();
        assert!(
            message.contains(REFUSAL),
            "a reader role that {label} is refused by the role check, not by {message:?}"
        );
        transaction.rollback()?;
    }
    Ok(())
}
