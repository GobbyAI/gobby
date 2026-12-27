use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::sync::{Mutex, mpsc};
use std::time::Duration as StdDuration;

use postgres::{Client, Config, NoTls, error::SqlState};
use uuid::Uuid;

use super::assets::{BASELINE_CHECKSUM, BASELINE_VERSION, EmbeddedMigration, MIGRATIONS};
use super::error::SchemaError;
use super::external::{ExternalPostgresObjectKind, gcode_postgres_objects};
use super::runner::{SchemaRunner, auth_schema_for, catalog_lock_retry, render_sql_for_schema};

static RECOVERY_MIGRATION: EmbeddedMigration = EmbeddedMigration {
    version: 421,
    filename: "421_recovery_probe.sql",
    checksum: "d63e14df78da3519a30caf2dac74341ab5f0c9aa05f7bec58174ec0adf383159",
    sql: "-- gobby:non-transactional\nCREATE UNIQUE INDEX CONCURRENTLY schema_recovery_idx ON recovery_values(id);\n",
};
static RECOVERY_MIGRATIONS: &[EmbeddedMigration] = &[RECOVERY_MIGRATION];

static DESTRUCTIVE_MIGRATION: EmbeddedMigration = EmbeddedMigration {
    version: 421,
    filename: "421_destructive_probe.sql",
    checksum: "c10820fc8be4c2bceab1610fd8372c8d864fd7c4a8985773cf903bae450b19e9",
    sql: "-- gobby:destructive\nCREATE TABLE gate_probe (id integer);\n",
};
static DESTRUCTIVE_MIGRATIONS: &[EmbeddedMigration] = &[DESTRUCTIVE_MIGRATION];

static GUARDED_MIGRATION: EmbeddedMigration = EmbeddedMigration {
    version: 421,
    filename: "421_guarded_probe.sql",
    checksum: "8d86f80f785ac4f918ce34ea7f0dca860266e91dbba95d8a2be0965a9cdd147a",
    sql: "DO $guard$\nBEGIN\n  IF to_regclass('legacy_probe_source') IS NOT NULL THEN\n    CREATE TABLE IF NOT EXISTS guarded_probe_copied (id integer);\n  END IF;\nEND\n$guard$;\n",
};
static GUARDED_MIGRATIONS: &[EmbeddedMigration] = &[GUARDED_MIGRATION];

static COPY_THEN_FENCE: EmbeddedMigration = EmbeddedMigration {
    version: 421,
    filename: "421_copy_probe.sql",
    checksum: "7ec5f3b7cf557fcee6903676bc89a7ff89ed0c1100e44775e5df1a01d3c38689",
    sql: "CREATE TABLE copy_probe (id integer);\n",
};
static DESTRUCTIVE_AFTER_COPY: EmbeddedMigration = EmbeddedMigration {
    version: 422,
    filename: "422_destructive_probe.sql",
    checksum: "c5824af6e3aa4151609e330dca97948d7ba3a22293248883d5fc4d335165638e",
    sql: "-- gobby:destructive\nCREATE TABLE drop_probe (id integer);\n",
};
static COPY_THEN_DESTRUCTIVE: &[EmbeddedMigration] = &[COPY_THEN_FENCE, DESTRUCTIVE_AFTER_COPY];

pub(super) static DATABASE_TEST_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn worktree_cleanup_target_preserves_legacy_rows_and_python_writes() -> anyhow::Result<()> {
    use crate::schema::catalog_manifest;
    use uuid::Uuid;

    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((database, mut owner)) = scratch_database()? else {
        return Ok(());
    };
    let next = MIGRATIONS
        .iter()
        .position(|migration| migration.version == 519)
        .expect("embedded worktree cleanup proof migration");
    let mut previous =
        SchemaRunner::with_migrations_for_test(&mut owner, "public", &MIGRATIONS[..next])?;
    previous.apply()?;
    assert_eq!(previous.current_version()?, 518);
    let before = catalog_manifest(&mut owner, "public")?;

    let (user, project, machine, worktree, task) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    owner.execute(
        "INSERT INTO users (id, email, name, password_hash)
         VALUES ($1, 'worktree-upgrade@example.invalid', 'Worktree upgrade', 'fixture')",
        &[&user],
    )?;
    owner.execute(
        "INSERT INTO machines (id, hostname, owner_user_id)
         VALUES ($1, 'worktree-upgrade', $2)",
        &[&machine, &user],
    )?;
    owner.execute(
        "INSERT INTO projects (id, name) VALUES ($1, 'Worktree upgrade')",
        &[&project],
    )?;
    owner.execute(
        "INSERT INTO tasks (id, project_id, title) VALUES ($1, $2, 'Worktree upgrade')",
        &[&task, &project],
    )?;
    let home = tempfile::tempdir()?;
    let checkout = home.path().join("checkout");
    let path = checkout.to_str().expect("UTF-8 fixture path");
    owner.execute(
        "INSERT INTO worktrees (id, project_id, machine_id, branch_name, worktree_path, base_branch)
         VALUES ($1, $2, $3, 'legacy', $4, 'original-base')",
        &[&worktree, &project, &machine, &path],
    )?;

    let mut upgrade = database.connect()?;
    let mut upgraded =
        SchemaRunner::with_migrations_for_test(&mut upgrade, "public", &MIGRATIONS[..=next])?;
    let report = upgraded.apply()?;
    assert!(!report.baseline_applied);
    assert_eq!(report.migrations_applied, 1);
    assert_eq!(upgraded.current_version()?, 519);
    let mut after = catalog_manifest(&mut owner, "public")?;
    for column in [
        "worktrees.base_commit_sha",
        "worktrees.cleanup_target_branch",
    ] {
        let index = after
            .columns
            .iter()
            .position(|item| item.name == column)
            .expect("the upgrade creates the cleanup proof column");
        assert_eq!(
            after.columns.remove(index).definition,
            "text|text|YES||NEVER"
        );
    }
    assert_eq!(
        after, before,
        "the upgrade adds only the cleanup proof columns"
    );
    let row = owner.query_one(
        "SELECT base_branch, cleanup_target_branch, base_commit_sha FROM worktrees WHERE id=$1",
        &[&worktree],
    )?;
    assert_eq!(row.get::<_, String>(0), "original-base");
    assert_eq!(row.get::<_, Option<String>>(1), None);
    assert_eq!(row.get::<_, Option<String>>(2), None);

    let base_commit = "0123456789abcdef0123456789abcdef01234567";
    owner.execute(
        "UPDATE worktrees SET cleanup_target_branch='landed', base_commit_sha=$2 WHERE id=$1",
        &[&worktree, &base_commit],
    )?;
    python_updates_worktree(&database, home.path(), machine, worktree, task)?;
    let row = owner.query_one(
        "SELECT status, task_id, base_branch, cleanup_target_branch, base_commit_sha
         FROM worktrees WHERE id=$1",
        &[&worktree],
    )?;
    assert_eq!(row.get::<_, String>(0), "stale");
    assert_eq!(row.get::<_, Uuid>(1), task);
    assert_eq!(row.get::<_, String>(2), "original-base");
    assert_eq!(row.get::<_, String>(3), "landed");
    assert_eq!(row.get::<_, String>(4), base_commit);
    Ok(())
}

fn python_updates_worktree(
    database: &ScratchDatabase,
    home: &std::path::Path,
    machine: uuid::Uuid,
    worktree: uuid::Uuid,
    task: uuid::Uuid,
) -> anyhow::Result<()> {
    std::fs::write(home.join("machine_id"), machine.to_string())?;
    let repository = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let output = std::process::Command::new("uv")
        .current_dir(repository)
        .env("GOBBY_HOME", home)
        .args([
            "run",
            "--no-sync",
            "--offline",
            "python",
            "-c",
            r"
import os
import sys

from psycopg.conninfo import make_conninfo

from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.worktrees import LocalWorktreeManager

dsn = make_conninfo(os.environ['DATABASE_URL'], dbname=sys.argv[1])
db = PostgresHubDatabase(dsn, runtime_role='gobby_daemon_runtime')
try:
    db.open()
    manager = LocalWorktreeManager(db)
    row = manager.get(sys.argv[2])
    assert row is not None and row.branch_name == 'legacy' and row.base_branch == 'original-base'
    updated = manager.update(sys.argv[2], status='stale', task_id=sys.argv[3])
    assert updated is not None and updated.status == 'stale' and str(updated.task_id) == sys.argv[3]
finally:
    db.close()
",
        ])
        .arg(&database.name)
        .arg(worktree.to_string())
        .arg(task.to_string())
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "Python worktree read/write probe {}",
        output.status
    );
    Ok(())
}

#[test]
fn code_index_write_fence_survives_upgrade_and_role_reuse() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_upgrading, mut upgrade)) = scratch_database()? else {
        return Ok(());
    };
    let next = MIGRATIONS
        .iter()
        .position(|migration| migration.version == 516)
        .expect("embedded code-index fence migration");
    let mut old_runner =
        SchemaRunner::with_migrations_for_test(&mut upgrade, "public", &MIGRATIONS[..next])?;
    old_runner.apply()?;
    assert_eq!(old_runner.current_version()?, 515);
    let runtime_default_grant: bool = upgrade
        .query_one(
            "SELECT EXISTS (
            SELECT FROM pg_catalog.pg_default_acl AS defaults
            CROSS JOIN LATERAL pg_catalog.aclexplode(defaults.defaclacl) AS acl
            WHERE defaults.defaclrole = current_user::regrole
              AND defaults.defaclnamespace = 'public'::regnamespace
              AND defaults.defaclobjtype = 'f'
              AND acl.grantee = 'gobby_daemon_runtime'::regrole
              AND acl.privilege_type = 'EXECUTE'
        )",
            &[],
        )?
        .get(0);
    assert!(runtime_default_grant);

    let report = SchemaRunner::new(&mut upgrade, "public")?.apply()?;
    assert!(!report.baseline_applied);
    assert_eq!(report.migrations_applied, MIGRATIONS.len() - next);

    let Some((_other, mut fresh)) = scratch_database()? else {
        anyhow::bail!("isolated hub became unavailable");
    };
    let report = SchemaRunner::new(&mut fresh, "public")?.apply()?;
    assert!(report.baseline_applied);
    let execute_and_owner = "SELECT
        pg_catalog.has_function_privilege('gobby_daemon_runtime', p.oid, 'EXECUTE'),
        pg_catalog.has_function_privilege('gobby_gcode_capability', p.oid, 'EXECUTE'),
        p.proowner
        FROM pg_catalog.pg_proc AS p
        WHERE p.oid = 'public.gobby_admit_code_index_write(text,bigint)'::regprocedure";
    let upgraded = upgrade.query_one(execute_and_owner, &[])?;
    let reused = fresh.query_one(execute_and_owner, &[])?;
    for row in [&upgraded, &reused] {
        assert!(!row.get::<_, bool>(0));
        assert!(row.get::<_, bool>(1));
    }
    assert_eq!(upgraded.get::<_, u32>(2), reused.get::<_, u32>(2));
    Ok(())
}

#[test]
fn code_index_write_fence_refuses_an_existing_owner_with_the_wrong_shape() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::new(&mut client, "public")?.apply()?;
    let migration = MIGRATIONS
        .iter()
        .find(|migration| {
            migration
                .filename
                .ends_with("_scoped_code_index_write_fence.sql")
        })
        .expect("embedded code-index fence migration");
    let remove_function = "DROP FUNCTION public.gobby_admit_code_index_write(text, bigint)";

    let mut control = client.transaction()?;
    control.batch_execute(remove_function)?;
    control.batch_execute(migration.sql)?;
    control.rollback()?;

    for tamper in [
        "ALTER ROLE gobby_code_fence_reader LOGIN",
        "GRANT gobby_code_fence_reader TO gobby_daemon_runtime",
        "GRANT pg_read_all_settings TO gobby_code_fence_reader",
    ] {
        let mut tx = client.transaction()?;
        tx.batch_execute(remove_function)?;
        tx.batch_execute(tamper)?;
        let error = tx
            .batch_execute(migration.sql)
            .expect_err("a tampered fence owner must be refused");
        assert_eq!(
            error.as_db_error().map(postgres::error::DbError::message),
            Some("gobby_code_fence_reader exists with an unexpected role shape"),
            "case: {tamper}",
        );
        tx.rollback()?;
    }
    Ok(())
}

fn native_only_terminals_fixture() -> anyhow::Result<Option<(ScratchDatabase, Client)>> {
    let Some((database, mut client)) = scratch_database()? else {
        return Ok(None);
    };
    let next = MIGRATIONS
        .iter()
        .position(|migration| migration.version > 502)
        .unwrap_or(MIGRATIONS.len());
    SchemaRunner::with_migrations_for_test(&mut client, "public", &MIGRATIONS[..next])?.apply()?;
    client.batch_execute("\
        INSERT INTO users(id,email,name,password_hash) VALUES
          ('10000000-0000-4000-8000-000000000001','native@test.invalid','test','test');
        INSERT INTO machines(id,hostname,owner_user_id) VALUES
          ('10000000-0000-4000-8000-000000000002','native-test','10000000-0000-4000-8000-000000000001');
        INSERT INTO projects(id,name) VALUES
          ('10000000-0000-4000-8000-000000000003','native terminals');
        INSERT INTO sessions(id,external_id,machine_id,source,project_id) VALUES
          ('10000000-0000-4000-8000-000000000004','native-test','10000000-0000-4000-8000-000000000002',
           'test','10000000-0000-4000-8000-000000000003');
        INSERT INTO terminals(id,backend,ownership,state,spawn_key,machine_id,project_id,locator,locator_key) VALUES
          ('10000000-0000-4000-8000-000000000005','native','gobby','pending','owned',
           '10000000-0000-4000-8000-000000000002','10000000-0000-4000-8000-000000000003',NULL,NULL),
          ('10000000-0000-4000-8000-000000000006','native','external','exited',NULL,
           '10000000-0000-4000-8000-000000000002','10000000-0000-4000-8000-000000000003','{}','external');
        INSERT INTO agent_runs(id,machine_id,parent_session_id,provider,prompt,terminal_id) VALUES
          ('10000000-0000-4000-8000-000000000007','10000000-0000-4000-8000-000000000002',
           '10000000-0000-4000-8000-000000000004','test','owned','10000000-0000-4000-8000-000000000005'),
          ('10000000-0000-4000-8000-000000000008','10000000-0000-4000-8000-000000000002',
           '10000000-0000-4000-8000-000000000004','test','external','10000000-0000-4000-8000-000000000006');
    ")?;
    Ok(Some((database, client)))
}

#[test]
fn native_only_terminals_migration_deletes_non_native_rows() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = native_only_terminals_fixture()? else {
        return Ok(());
    };
    SchemaRunner::new(&mut client, "public")?.apply()?;
    let terminals = client.query("SELECT id FROM terminals ORDER BY id", &[])?;
    assert_eq!(terminals.len(), 1);
    let owned = Uuid::parse_str("10000000-0000-4000-8000-000000000005")?;
    assert_eq!(terminals[0].get::<_, Uuid>(0), owned);
    let runs = client.query(
        "SELECT prompt, terminal_id FROM agent_runs ORDER BY prompt",
        &[],
    )?;
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].get::<_, String>(0), "external");
    assert_eq!(runs[0].get::<_, Option<Uuid>>(1), None);
    assert_eq!(runs[1].get::<_, Option<Uuid>>(1), Some(owned));
    assert_eq!(
        SchemaRunner::new(&mut client, "public")?
            .apply()?
            .migrations_applied,
        0
    );
    Ok(())
}

#[test]
fn native_only_terminals_migration_narrows_checks() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = native_only_terminals_fixture()? else {
        return Ok(());
    };
    SchemaRunner::new(&mut client, "public")?.apply()?;
    for (column, value) in [("backend", "other"), ("ownership", "external")] {
        let error = client
            .execute(&format!("UPDATE terminals SET {column} = $1"), &[&value])
            .expect_err("native-owned terminal contract rejects other values");
        assert_eq!(error.code(), Some(&SqlState::CHECK_VIOLATION));
    }
    let columns: i64 = client
        .query_one(
            "SELECT count(*) FROM information_schema.columns WHERE table_schema = 'public' \
         AND table_name = 'terminals' AND column_name IN ('session_name','window_id')",
            &[],
        )?
        .get(0);
    assert_eq!(columns, 0);
    Ok(())
}

fn preflight_migrations(sql: &'static str) -> &'static [EmbeddedMigration] {
    let checksum = Box::leak(super::assets::sha256_hex(sql.as_bytes()).into_boxed_str());
    Box::leak(Box::new([EmbeddedMigration {
        version: 421,
        filename: "421_data_preflight_probe.sql",
        checksum,
        sql,
    }]))
}

#[test]
fn data_preflight_refuses_transaction_control_before_any_execution() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::with_migrations_for_test(&mut client, "public", &[])?.apply()?;
    let migrations = preflight_migrations(
        "CREATE TABLE preflight_partial (id int);\n/* transaction escape */ COMMIT;",
    );
    let mut runner = SchemaRunner::with_migrations_for_test(&mut client, "public", migrations)?;
    let error = runner
        .preflight()
        .expect_err("COMMIT must never escape the proof transaction")
        .to_string();
    assert!(error.contains("421_data_preflight_probe.sql"), "{error}");
    assert!(error.contains("transaction control"), "{error}");
    assert!(error.contains("COMMIT"), "{error}");
    assert_eq!(runner.current_version()?, BASELINE_VERSION);
    assert_eq!(
        client
            .query_one("SELECT to_regclass('preflight_partial')::text", &[])?
            .get::<_, Option<String>>(0),
        None
    );
    Ok(())
}

#[test]
fn data_preflight_detects_legacy_row_and_rolls_back_every_statement() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::with_migrations_for_test(&mut client, "public", &[])?.apply()?;
    client.batch_execute("CREATE TABLE legacy_preflight (criteria text, touched bool DEFAULT false);
        INSERT INTO legacy_preflight(criteria) VALUES ('');
        ALTER TABLE legacy_preflight ADD CONSTRAINT criteria_required CHECK (criteria <> '') NOT VALID;")?;
    let migrations = preflight_migrations(
        "CREATE TABLE preflight_partial (id int);
        UPDATE legacy_preflight SET touched = true;",
    );
    let mut runner = SchemaRunner::with_migrations_for_test(&mut client, "public", migrations)?;
    assert_eq!(runner.plan()?.pending_versions, vec![421]);
    let error = runner
        .preflight()
        .expect_err("legacy row must fail the pending UPDATE")
        .to_string();
    assert!(error.contains("421_data_preflight_probe.sql"), "{error}");
    assert!(error.contains("UPDATE legacy_preflight"), "{error}");
    assert!(error.contains("criteria_required"), "{error}");
    assert_eq!(runner.current_version()?, BASELINE_VERSION);
    assert_eq!(runner.plan()?.pending_versions, vec![421]);
    let row = client.query_one(
        "SELECT criteria, touched, to_regclass('preflight_partial')::text FROM legacy_preflight",
        &[],
    )?;
    assert_eq!(row.get::<_, String>(0), "");
    assert!(!row.get::<_, bool>(1));
    assert_eq!(row.get::<_, Option<String>>(2), None);
    Ok(())
}

#[test]
fn data_preflight_restores_initial_constraint_modes_between_migrations() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::with_migrations_for_test(&mut client, "public", &[])?.apply()?;
    client.batch_execute(
        "CREATE TABLE preflight_parent (id int PRIMARY KEY);
         CREATE TABLE preflight_child (id int REFERENCES preflight_parent(id)
             DEFERRABLE INITIALLY DEFERRED);",
    )?;
    let first = &preflight_migrations("SELECT 1;")[0];
    let second = &preflight_migrations(
        "INSERT INTO preflight_child VALUES (1); INSERT INTO preflight_parent VALUES (1);",
    )[0];
    let migrations = Box::leak(Box::new([
        EmbeddedMigration {
            version: 421,
            filename: first.filename,
            checksum: first.checksum,
            sql: first.sql,
        },
        EmbeddedMigration {
            version: 422,
            filename: "422_deferred_probe.sql",
            checksum: second.checksum,
            sql: second.sql,
        },
    ]));
    let mut runner = SchemaRunner::with_migrations_for_test(&mut client, "public", migrations)?;
    assert_eq!(runner.preflight()?.pending_versions, vec![421, 422]);
    assert_eq!(runner.current_version()?, BASELINE_VERSION);
    assert_eq!(
        client
            .query_one("SELECT count(*) FROM preflight_child", &[])?
            .get::<_, i64>(0),
        0
    );
    SchemaRunner::with_migrations_for_test(&mut client, "public", migrations)?.apply()?;
    assert_eq!(
        client
            .query_one("SELECT count(*) FROM preflight_child", &[])?
            .get::<_, i64>(0),
        1
    );
    Ok(())
}

#[test]
fn data_preflight_success_rolls_back_schema_data_and_receipts() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::with_migrations_for_test(&mut client, "public", &[])?.apply()?;
    client.batch_execute(
        "CREATE TABLE preflight_data (value int); INSERT INTO preflight_data VALUES (1);",
    )?;
    let migrations = preflight_migrations(
        "CREATE TABLE preflight_partial (id int);
        UPDATE preflight_data SET value = 2;",
    );
    let mut runner = SchemaRunner::with_migrations_for_test(&mut client, "public", migrations)?;
    let report = runner.preflight()?;
    assert_eq!(report.pending_versions, vec![421]);
    assert_eq!(runner.current_version()?, BASELINE_VERSION);
    assert_eq!(runner.plan()?.pending_versions, vec![421]);
    let row = client.query_one(
        "SELECT value, to_regclass('preflight_partial')::text FROM preflight_data",
        &[],
    )?;
    assert_eq!(row.get::<_, i32>(0), 1);
    assert_eq!(row.get::<_, Option<String>>(1), None);
    Ok(())
}

#[test]
fn data_preflight_refuses_non_transactional_migrations_without_execution() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::with_migrations_for_test(&mut client, "public", &[])?.apply()?;
    let migrations = preflight_migrations(
        "-- gobby:non-transactional\nCREATE TABLE preflight_partial (id int);",
    );
    let mut runner = SchemaRunner::with_migrations_for_test(&mut client, "public", migrations)?;
    let error = runner
        .preflight()
        .expect_err("cannot rollback-prove non-transactional SQL")
        .to_string();
    assert!(error.contains("421_data_preflight_probe.sql"), "{error}");
    assert!(error.contains("non-transactional"), "{error}");
    assert_eq!(runner.current_version()?, BASELINE_VERSION);
    assert_eq!(
        client
            .query_one("SELECT to_regclass('preflight_partial')::text", &[])?
            .get::<_, Option<String>>(0),
        None
    );
    Ok(())
}

const PRIOR_BASELINE_VERSION: i32 = 419;
const PRIOR_BASELINE_CHECKSUM: &str =
    "a361cb10d591e82aeb0e1ce04eb09e64e468ef571dcd3ae492eccb16cbb4ce81";

const GCODE_RLS_TABLES: [&str; 14] = [
    "code_indexed_projects",
    "code_indexed_project_states",
    "code_indexed_file_states",
    "code_indexed_files",
    "code_symbols",
    "code_imports",
    "code_calls",
    "code_inheritance",
    "code_content_chunks",
    "code_index_projection_cleanup_pending",
    "code_index_prune_dirty_projects",
    "code_communities",
    "code_overlay_pins",
    "code_overlay_pin_gaps",
];

pub(super) struct ScratchDatabase {
    admin: Client,
    /// The hub's maintenance URL, for reaping the principal roles this database marked.
    maintenance_url: String,
    config: Config,
    name: String,
    owned_roles: Vec<String>,
}

impl ScratchDatabase {
    fn create(database_url: &str) -> anyhow::Result<(Self, Client)> {
        let maintenance_url = gobby_test_support::hub_guard::maintenance_url(database_url);
        let config: Config = database_url.parse()?;
        let mut admin = config.connect(NoTls)?;
        let name = format!("gcore_schema_unit_{}", Uuid::new_v4().simple());
        admin.batch_execute(&format!("CREATE DATABASE {name}"))?;
        let mut scratch_config = config;
        scratch_config.dbname(&name);
        let mut client = scratch_config.connect(NoTls)?;
        client.batch_execute("CREATE EXTENSION IF NOT EXISTS pg_search")?;
        Ok((
            Self {
                admin,
                maintenance_url,
                config: scratch_config,
                name,
                owned_roles: Vec::new(),
            },
            client,
        ))
    }

    fn connect(&self) -> Result<Client, postgres::Error> {
        self.config.connect(NoTls)
    }

    fn track_role(&mut self, role: &str) {
        self.owned_roles.push(role.to_owned());
    }

    fn connect_as(&self, user: &str, password: &str) -> Result<Client, postgres::Error> {
        let mut config = self.config.clone();
        config.user(user).password(password);
        config.connect(NoTls)
    }
}

impl Drop for ScratchDatabase {
    fn drop(&mut self) {
        let _ = self.admin.batch_execute(&format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            self.name
        ));
        for role in &self.owned_roles {
            let result = self
                .admin
                .batch_execute(&format!("DROP ROLE IF EXISTS {role}"));
            assert!(
                result.is_ok() || std::thread::panicking(),
                "failed to remove owned test role {role}: {result:?}"
            );
        }
        // Principal roles the dropped database issued are marked with its name; reclaim them.
        let reaped =
            gobby_test_support::database::reap_orphaned_principal_roles(&self.maintenance_url);
        assert!(
            reaped.is_ok() || std::thread::panicking(),
            "failed to reap the principal roles of {}: {reaped:?}",
            self.name
        );
    }
}

const TEST_HUB: &str = "postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test";
const LIVE_HUB: &str = "postgresql://gobby:gobby@localhost:60891/gobby";

/// The one environment read of this file: `DATABASE_URL` through the shared guard entry.
fn database_url_from(
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<String, gobby_test_support::hub_guard::DbUrlError> {
    gobby_test_support::hub_guard::database_url_with_env(env)
}

#[test]
fn database_url_comes_from_the_shared_entry() {
    use gobby_test_support::hub_guard::DbUrlError;
    let only_database_url = |name: &str| (name == "DATABASE_URL").then(|| TEST_HUB.to_string());
    assert_eq!(
        database_url_from(&only_database_url),
        Ok(TEST_HUB.to_string())
    );
    let live_hub = |name: &str| (name == "DATABASE_URL").then(|| LIVE_HUB.to_string());
    assert!(matches!(
        database_url_from(&live_hub),
        Err(DbUrlError::Refused(_))
    ));
}

pub(super) fn scratch_database() -> anyhow::Result<Option<(ScratchDatabase, Client)>> {
    let database_url = match database_url_from(&|name| env::var(name).ok()) {
        Ok(url) => url,
        Err(gobby_test_support::hub_guard::DbUrlError::Unset) => {
            eprintln!("DATABASE_URL is unset; skipping PostgreSQL schema test");
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    ScratchDatabase::create(&database_url).map(Some)
}

#[test]
fn scratch_drop_reaps_the_principal_roles_its_database_marked() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((mut database, client)) = scratch_database()? else {
        return Ok(());
    };
    // The auth schema marks each role it issues with `<database>:<schema>`; plant one so.
    let role = format!("gobby_agent_{}_1", Uuid::new_v4().simple());
    database.admin.batch_execute(&format!(
        "CREATE ROLE {role} NOLOGIN; COMMENT ON ROLE {role} IS '{}:gobby_agent_auth'",
        database.name
    ))?;
    let mut probe_config = database.config.clone();
    probe_config.dbname("postgres");
    drop(client);
    drop(database);

    let mut probe = probe_config.connect(NoTls)?;
    let survived: bool = probe
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = $1)",
            &[&role],
        )?
        .get(0);
    if survived {
        probe.batch_execute(&format!("DROP ROLE IF EXISTS {role}"))?;
    }
    assert!(
        !survived,
        "a principal role the scratch database marked outlived it"
    );
    Ok(())
}

fn install_baseline(client: &mut Client) -> anyhow::Result<()> {
    SchemaRunner::new(client, "public")?
        .with_catalog_lock_wait(
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
        )
        .apply()?;
    Ok(())
}

fn projection_change_sequence_cache_size(client: &mut Client) -> anyhow::Result<i64> {
    Ok(client
        .query_one(
            "SELECT seqcache FROM pg_sequence \
             WHERE seqrelid = pg_get_serial_sequence(\
                 'embedding_projection_changes', 'sequence'\
             )::regclass",
            &[],
        )?
        .get(0))
}

fn assert_runtime_crud_privileges(client: &mut Client, table: &str) -> anyhow::Result<()> {
    for privilege in ["SELECT", "INSERT", "UPDATE", "DELETE"] {
        let granted: bool = client
            .query_one(
                "SELECT has_table_privilege('gobby_daemon_runtime', $1, $2)",
                &[&table, &privilege],
            )?
            .get(0);
        assert!(
            granted,
            "runtime role lacks {privilege} privilege on {table}"
        );
    }
    Ok(())
}

fn assert_gcode_rls_policies(client: &mut Client) -> anyhow::Result<()> {
    let rows = client.query(
        "SELECT tablename, policyname, cmd, COALESCE(qual, ''), COALESCE(with_check, '') \
         FROM pg_policies \
         WHERE schemaname = 'public' \
         AND roles @> ARRAY['gobby_gcode_capability']::name[] \
         AND policyname LIKE 'gobby_gcode_project_%' \
         ORDER BY tablename, policyname",
        &[],
    )?;
    let mut actual = BTreeMap::<String, Vec<(String, String, String, String)>>::new();
    for row in rows {
        actual.entry(row.get(0)).or_default().push((
            row.get(1),
            row.get(2),
            row.get(3),
            row.get(4),
        ));
    }
    let expected = [
        ("gobby_gcode_project_delete".to_owned(), "DELETE".to_owned()),
        ("gobby_gcode_project_insert".to_owned(), "INSERT".to_owned()),
        ("gobby_gcode_project_read".to_owned(), "SELECT".to_owned()),
        ("gobby_gcode_project_update".to_owned(), "UPDATE".to_owned()),
    ];
    for table in GCODE_RLS_TABLES {
        let policies = actual
            .remove(table)
            .expect("gcode table must have RLS policies");
        let operations: Vec<(String, String)> = policies
            .iter()
            .map(|(name, command, _, _)| (name.clone(), command.clone()))
            .collect();
        // Pin gaps are replaced with DELETE/INSERT and intentionally expose no UPDATE.
        let expected_operations = if table == "code_overlay_pin_gaps" {
            &expected[..3]
        } else {
            &expected[..]
        };
        assert_eq!(operations, expected_operations);
        for (_, command, using_expression, check_expression) in policies {
            let predicate = format!("{using_expression} {check_expression}");
            if command == "SELECT"
                && !["code_overlay_pins", "code_overlay_pin_gaps"].contains(&table)
            {
                assert!(predicate.contains("current_read_code_project_ids"));
            } else {
                assert!(predicate.contains("current_code_overlay_project_id"));
                assert!(predicate.contains("current_project_id"));
                assert!(!predicate.contains("current_read_code_project_ids"));
            }
            if [
                "code_indexed_project_states",
                "code_indexed_file_states",
                "code_index_prune_dirty_projects",
                "code_communities",
                "code_overlay_pins",
                "code_overlay_pin_gaps",
            ]
            .contains(&table)
            {
                // Migration 479 exposes cross-machine file references to content GC;
                // the issuing-machine restriction still applies to every write.
                if table == "code_indexed_file_states" && command == "SELECT" {
                    assert!(!predicate.contains("current_machine_id"));
                } else {
                    assert!(predicate.contains("current_machine_id"));
                }
            }
            assert_ne!(predicate.trim().to_ascii_lowercase(), "true");
            if table == "code_overlay_pins" && ["INSERT", "UPDATE"].contains(&command.as_str()) {
                assert!(check_expression.contains("source_project_id"));
            }
        }
    }
    // project_checkouts is read-only for gcode: SELECT plus the UPDATE policy
    // that authorizes SELECT ... FOR SHARE under FORCE RLS while denying writes.
    let checkout_policies = actual
        .remove("project_checkouts")
        .expect("project_checkouts must carry the scoped gcode read/update policies");
    let checkout_operations: Vec<(String, String)> = checkout_policies
        .iter()
        .map(|(name, command, _, _)| (name.clone(), command.clone()))
        .collect();
    assert_eq!(
        checkout_operations,
        [
            ("gobby_gcode_project_read".to_owned(), "SELECT".to_owned()),
            ("gobby_gcode_project_update".to_owned(), "UPDATE".to_owned()),
        ]
    );
    for (name, _, using_expression, check_expression) in checkout_policies {
        assert!(using_expression.contains("current_project_id"));
        assert!(using_expression.contains("current_machine_id"));
        if name == "gobby_gcode_project_update" {
            assert_eq!(check_expression, "false");
        }
    }
    // Migration 490 scopes gcode's SELECT on task rows to the bound project; the
    // dependency read reaches tasks through that same policy.
    let task_policies = actual
        .remove("tasks")
        .expect("tasks must carry the scoped gcode read policy");
    assert_eq!(
        task_policies
            .iter()
            .map(|(name, command, _, _)| (name.as_str(), command.as_str()))
            .collect::<Vec<_>>(),
        [("gobby_gcode_project_read", "SELECT")]
    );
    assert!(task_policies[0].2.contains("current_project_id"));
    let dependency_policies = actual
        .remove("task_dependencies")
        .expect("task_dependencies must carry the scoped gcode read policy");
    assert_eq!(
        dependency_policies
            .iter()
            .map(|(name, command, _, _)| (name.as_str(), command.as_str()))
            .collect::<Vec<_>>(),
        [("gobby_gcode_project_read", "SELECT")]
    );
    assert!(dependency_policies[0].2.contains("FROM tasks t"));
    assert!(
        actual.is_empty(),
        "unexpected gcode RLS policies: {actual:?}"
    );
    Ok(())
}

#[test]
fn fresh_baseline_creates_config_revision_state() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };

    install_baseline(&mut client)?;

    let revision: i64 = client
        .query_one("SELECT revision FROM config_state WHERE id", &[])?
        .get(0);
    assert_eq!(revision, 0);
    let config_revision: i64 = client
        .query_one(
            "INSERT INTO config_store(key, value) VALUES ('test.key', 'value') RETURNING revision",
            &[],
        )?
        .get(0);
    assert_eq!(config_revision, 0);
    Ok(())
}

#[test]
fn fresh_baseline_creates_embedding_coordination_state() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };

    install_baseline(&mut client)?;

    let coordination_columns: Vec<String> = client
        .query(
            "SELECT column_name FROM information_schema.columns
             WHERE table_schema = 'public' AND table_name = 'embedding_generation_acks'
             ORDER BY ordinal_position",
            &[],
        )?
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(
        coordination_columns,
        [
            "daemon_instance_id",
            "generation",
            "committed_revision",
            "acknowledged",
            "lease_expires_at",
            "updated_at",
        ]
    );
    let change_columns: Vec<String> = client
        .query(
            "SELECT column_name FROM information_schema.columns
             WHERE table_schema = 'public' AND table_name = 'embedding_projection_changes'
             ORDER BY ordinal_position",
            &[],
        )?
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(
        change_columns,
        [
            "sequence",
            "source_kind",
            "source_id",
            "is_tombstone",
            "created_at",
        ]
    );
    assert_eq!(projection_change_sequence_cache_size(&mut client)?, 1);
    for table in ["embedding_generation_acks", "embedding_projection_changes"] {
        assert_runtime_crud_privileges(&mut client, table)?;
    }
    Ok(())
}

#[test]
fn fresh_baseline_grants_terminals_to_daemon_runtime() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };

    install_baseline(&mut client)?;
    assert_runtime_crud_privileges(&mut client, "terminals")?;
    let gcode_select: bool = client
        .query_one(
            "SELECT has_table_privilege('gobby_gcode_capability', 'terminals', 'SELECT')",
            &[],
        )?
        .get(0);
    assert!(!gcode_select, "scoped gcode must not SELECT terminals");
    Ok(())
}

#[test]
fn interactive_principal_binds_only_registered_worktree_overlays() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    install_baseline(&mut client)?;

    let machine_id = Uuid::new_v4();
    let owner_user_id = Uuid::new_v4();
    let project_id = Uuid::new_v4();
    let unrelated_project_id = Uuid::new_v4();
    let session_id = Uuid::new_v4();
    let deployment_token = format!("ix-overlay-{}", Uuid::new_v4().simple());
    let main_password = format!("gobby-ix-main-{}", Uuid::new_v4().simple());
    let overlay_password = format!("gobby-ix-overlay-{}", Uuid::new_v4().simple());

    client.execute(
        "INSERT INTO users(id, email, name, password_hash) \
         VALUES ($1, 'schema-ix@example.invalid', 'Schema Interactive', 'test-only')",
        &[&owner_user_id],
    )?;
    client.execute(
        "INSERT INTO machines(id, hostname, owner_user_id) VALUES ($1, 'schema-ix', $2)",
        &[&machine_id, &owner_user_id],
    )?;
    client.execute(
        "INSERT INTO projects(id, name) VALUES ($1, 'parent'), ($2, 'unrelated')",
        &[&project_id, &unrelated_project_id],
    )?;
    client.execute(
        "INSERT INTO project_checkouts(machine_id, project_id, root_path) \
         VALUES ($1, $2, '/tmp/gobby-ix-parent'), ($1, $3, '/tmp/gobby-ix-unrelated')",
        &[&machine_id, &project_id, &unrelated_project_id],
    )?;
    client.execute(
        "INSERT INTO sessions(id, external_id, machine_id, source, project_id) \
         VALUES ($1, 'schema-interactive', $2, 'test', $3)",
        &[&session_id, &machine_id, &project_id],
    )?;
    client.execute(
        "INSERT INTO worktrees(id, project_id, machine_id, branch_name, worktree_path) \
         VALUES ($1, $2, $3, 'schema-ix', '/tmp/gobby-ix-worktree')",
        &[&Uuid::new_v4(), &project_id, &machine_id],
    )?;
    let overlay_project_id: Uuid = client
        .query_one(
            "SELECT gobby_agent_auth.code_index_project_id('/tmp/gobby-ix-worktree')",
            &[],
        )?
        .get(0);
    let unregistered_overlay_id: Uuid = client
        .query_one(
            "SELECT gobby_agent_auth.code_index_project_id('/tmp/gobby-ix-elsewhere')",
            &[],
        )?
        .get(0);

    const ISSUE_SQL: &str = "SELECT role_name::TEXT, credential_generation, reused \
         FROM gobby_agent_auth.issue_or_reuse_interactive_principal( \
             $1, $2, $3, $4, clock_timestamp() + INTERVAL '10 minutes', $5, $6 \
         )";
    let main_row = client.query_one(
        ISSUE_SQL,
        &[
            &deployment_token,
            &machine_id,
            &project_id,
            &session_id,
            &main_password,
            &None::<Uuid>,
        ],
    )?;
    let main_role: String = main_row.get(0);
    assert!(!main_row.get::<_, bool>(2));
    let overlay_row = client.query_one(
        ISSUE_SQL,
        &[
            &deployment_token,
            &machine_id,
            &project_id,
            &session_id,
            &overlay_password,
            &Some(overlay_project_id),
        ],
    )?;
    let overlay_role: String = overlay_row.get(0);
    assert!(!overlay_row.get::<_, bool>(2));
    assert_ne!(
        main_role, overlay_role,
        "main and overlay callers must not share a role"
    );
    assert_ne!(
        main_row.get::<_, i32>(1),
        overlay_row.get::<_, i32>(1),
        "generations stay unique per project"
    );

    let reused_overlay = client.query_one(
        ISSUE_SQL,
        &[
            &deployment_token,
            &machine_id,
            &project_id,
            &session_id,
            &"ignored-on-reuse",
            &Some(overlay_project_id),
        ],
    )?;
    assert_eq!(reused_overlay.get::<_, String>(0), overlay_role);
    assert!(
        reused_overlay.get::<_, bool>(2),
        "same overlay must reuse its binding"
    );
    let reused_main = client.query_one(
        ISSUE_SQL,
        &[
            &deployment_token,
            &machine_id,
            &project_id,
            &session_id,
            &"ignored-on-reuse",
            &None::<Uuid>,
        ],
    )?;
    assert_eq!(reused_main.get::<_, String>(0), main_role);
    assert!(
        reused_main.get::<_, bool>(2),
        "main checkout must reuse its own binding"
    );

    let bound_overlays: Vec<(String, Option<Uuid>)> = client
        .query(
            "SELECT role_name::TEXT, code_overlay_project_id \
             FROM gobby_agent_auth.principal_bindings \
             WHERE owner_kind = 'interactive' AND deployment_token = $1 \
             ORDER BY credential_generation",
            &[&deployment_token],
        )?
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    assert_eq!(
        bound_overlays,
        vec![
            (main_role.clone(), None),
            (overlay_role.clone(), Some(overlay_project_id)),
        ]
    );

    let error = client
        .query_one(
            ISSUE_SQL,
            &[
                &deployment_token,
                &machine_id,
                &project_id,
                &session_id,
                &"unregistered",
                &Some(unregistered_overlay_id),
            ],
        )
        .expect_err("an unregistered overlay must be refused");
    assert_eq!(
        error.as_db_error().map(|db| db.code()),
        Some(&SqlState::FOREIGN_KEY_VIOLATION)
    );
    let error = client
        .query_one(
            ISSUE_SQL,
            &[
                &deployment_token,
                &machine_id,
                &project_id,
                &session_id,
                &"self-overlay",
                &Some(project_id),
            ],
        )
        .expect_err("the parent project is not an overlay");
    assert_eq!(
        error.as_db_error().map(|db| db.code()),
        Some(&SqlState::INVALID_PARAMETER_VALUE)
    );

    client.execute(
        "INSERT INTO code_indexed_projects(id) VALUES ($1)",
        &[&project_id],
    )?;

    let validation = (|| -> anyhow::Result<()> {
        let mut scoped = database.connect_as(&overlay_role, &overlay_password)?;
        let visible_parent: bool = scoped
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM code_indexed_projects WHERE id = $1)",
                &[&project_id],
            )?
            .get(0);
        assert!(
            visible_parent,
            "overlay principal must read the parent index"
        );
        scoped.execute(
            "INSERT INTO code_indexed_projects(id) VALUES ($1)",
            &[&overlay_project_id],
        )?;
        scoped.execute(
            "INSERT INTO code_indexed_project_states( \
                 machine_id, project_id, root_path, total_files, total_symbols \
             ) VALUES ($1, $2, '/tmp/gobby-ix-worktree', 1, 0)",
            &[&machine_id, &overlay_project_id],
        )?;
        assert_eq!(
            scoped.execute(
                "UPDATE code_indexed_projects SET updated_at = NOW() WHERE id = $1",
                &[&project_id],
            )?,
            0,
            "overlay principal must not update parent facts",
        );
        let error = scoped
            .execute(
                "INSERT INTO code_indexed_projects(id) VALUES ($1)",
                &[&unrelated_project_id],
            )
            .expect_err("overlay principal must not write unrelated projects");
        assert_eq!(error.code(), Some(&SqlState::INSUFFICIENT_PRIVILEGE));
        drop(scoped);

        let mut main_scoped = database.connect_as(&main_role, &main_password)?;
        let visible_projects: i64 = main_scoped
            .query_one("SELECT count(*) FROM code_indexed_projects", &[])?
            .get(0);
        assert_eq!(
            visible_projects, 2,
            "main checkout reads the registered local sibling overlay"
        );
        let error = main_scoped
            .execute(
                "INSERT INTO code_indexed_project_states( \
                     machine_id, project_id, root_path, total_files, total_symbols \
                 ) VALUES ($1, $2, '/tmp/gobby-ix-worktree', 1, 0)",
                &[&machine_id, &overlay_project_id],
            )
            .expect_err("main checkout principal must not write the overlay");
        assert_eq!(error.code(), Some(&SqlState::INSUFFICIENT_PRIVILEGE));
        Ok(())
    })();

    let rotated = client.query_one(
        "SELECT role_name::TEXT, credential_generation \
         FROM gobby_agent_auth.rotate_interactive_principal( \
             $1, $2, $3, $4, clock_timestamp() + INTERVAL '10 minutes', $5, \
             clock_timestamp() + INTERVAL '1 minute', $6 \
         )",
        &[
            &deployment_token,
            &machine_id,
            &project_id,
            &session_id,
            &"rotated-overlay",
            &Some(overlay_project_id),
        ],
    );
    validation?;
    let rotated = rotated?;
    let rotated_role: String = rotated.get(0);
    let rotated_overlay: Option<Uuid> = client
        .query_one(
            "SELECT code_overlay_project_id FROM gobby_agent_auth.principal_bindings \
             WHERE role_name = $1",
            &[&rotated_role],
        )?
        .get(0);
    assert_eq!(rotated_overlay, Some(overlay_project_id));
    let draining_main: bool = client
        .query_one(
            "SELECT predecessor_drain_deadline IS NOT NULL \
             FROM gobby_agent_auth.principal_bindings WHERE role_name = $1",
            &[&main_role],
        )?
        .get(0);
    assert!(
        !draining_main,
        "rotating the overlay must leave the main binding alone"
    );
    assert_gcode_rls_policies(&mut client)?;
    Ok(())
}

/// A role's `VALID UNTIL`, its binding's grant expiry and drain deadline, as epoch seconds.
struct RoleExpiry {
    role_until: f64,
    grant_expires: f64,
    drain_deadline: Option<f64>,
}

impl RoleExpiry {
    fn read(client: &mut Client, role: &str) -> anyhow::Result<Self> {
        let row = client.query_one(
            "SELECT extract(epoch FROM r.rolvaliduntil)::float8, \
                    extract(epoch FROM pb.expires_at)::float8, \
                    extract(epoch FROM pb.predecessor_drain_deadline)::float8 \
             FROM gobby_agent_auth.principal_bindings AS pb \
             JOIN pg_roles AS r ON r.rolname::TEXT = pb.role_name::TEXT \
             WHERE pb.role_name::TEXT = $1",
            &[&role],
        )?;
        Ok(Self {
            role_until: row.get(0),
            grant_expires: row.get(1),
            drain_deadline: row.get(2),
        })
    }

    /// The role outlives its grant by one grant lifetime: the lifetime the caller requested,
    /// less the few milliseconds the call took to start.
    fn assert_one_lifetime_past_grant(&self, lifetime_seconds: f64, what: &str) {
        let gap = self.role_until - self.grant_expires;
        assert!(
            gap > lifetime_seconds - 10.0 && gap <= lifetime_seconds,
            "{what}: role VALID UNTIL must be grant expiry + {lifetime_seconds} s, got + {gap} s"
        );
    }
}

#[test]
fn interactive_role_expiry_follows_the_grant_and_rewrites_only_when_short() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((mut database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    install_baseline(&mut client)?;

    let machine_id = Uuid::new_v4();
    let owner_user_id = Uuid::new_v4();
    let project_id = Uuid::new_v4();
    let session_id = Uuid::new_v4();
    let deployment_token = format!("ix-expiry-{}", Uuid::new_v4().simple());
    client.execute(
        "INSERT INTO users(id, email, name, password_hash) \
         VALUES ($1, 'schema-expiry@example.invalid', 'Schema Expiry', 'test-only')",
        &[&owner_user_id],
    )?;
    client.execute(
        "INSERT INTO machines(id, hostname, owner_user_id) VALUES ($1, 'schema-expiry', $2)",
        &[&machine_id, &owner_user_id],
    )?;
    client.execute(
        "INSERT INTO projects(id, name) VALUES ($1, 'expiry')",
        &[&project_id],
    )?;
    client.execute(
        "INSERT INTO project_checkouts(machine_id, project_id, root_path) \
         VALUES ($1, $2, '/tmp/gobby-ix-expiry')",
        &[&machine_id, &project_id],
    )?;
    client.execute(
        "INSERT INTO sessions(id, external_id, machine_id, source, project_id) \
         VALUES ($1, 'schema-expiry', $2, 'test', $3)",
        &[&session_id, &machine_id, &project_id],
    )?;

    const LIFETIME: f64 = 600.0;
    const ISSUE_SQL: &str = "SELECT role_name::TEXT, reused \
         FROM gobby_agent_auth.issue_or_reuse_interactive_principal( \
             $1, $2, $3, $4, clock_timestamp() + make_interval(secs => $5), $6, NULL::uuid \
         )";
    let issue = |client: &mut Client, lifetime: f64| -> anyhow::Result<(String, bool)> {
        let password = format!("gobby-ix-expiry-{}", Uuid::new_v4().simple());
        let row = client.query_one(
            ISSUE_SQL,
            &[
                &deployment_token,
                &machine_id,
                &project_id,
                &session_id,
                &lifetime,
                &password,
            ],
        )?;
        Ok((row.get(0), row.get(1)))
    };

    // (3) Creation: the role lives one grant lifetime past the grant.
    let (role, reused) = issue(&mut client, LIFETIME)?;
    assert!(!reused);
    let created = RoleExpiry::read(&mut client, &role)?;
    created.assert_one_lifetime_past_grant(LIFETIME, "create");

    // (1) Reuse whose grant still ends inside the role's life: no role DDL, the grant moves.
    let (same, reused) = issue(&mut client, 1.5 * LIFETIME)?;
    assert_eq!(same, role);
    assert!(reused);
    let kept = RoleExpiry::read(&mut client, &role)?;
    assert_eq!(
        kept.role_until, created.role_until,
        "a reuse inside the role's life must not rewrite VALID UNTIL"
    );
    assert!(
        kept.grant_expires > created.grant_expires,
        "the reuse must still advance the binding's grant expiry"
    );

    // (2) Reuse whose grant would outlive the role: VALID UNTIL moves to grant + lifetime. The
    // request ends after step (1)'s, because a reuse never moves the binding earlier (513);
    // R1b and R8 own a shorter request.
    database.admin.batch_execute(&format!(
        "DO $$ BEGIN EXECUTE format('ALTER ROLE %I VALID UNTIL %L', '{role}', \
             clock_timestamp() + INTERVAL '1 minute'); END $$"
    ))?;
    let (same, reused) = issue(&mut client, 2.0 * LIFETIME)?;
    assert_eq!(same, role);
    assert!(reused);
    RoleExpiry::read(&mut client, &role)?
        .assert_one_lifetime_past_grant(2.0 * LIFETIME, "short reuse");

    // (4) Rotation retires the predecessor's login at its drain deadline.
    let rotated: String = client
        .query_one(
            "SELECT role_name::TEXT \
             FROM gobby_agent_auth.rotate_interactive_principal( \
                 $1, $2, $3, $4, clock_timestamp() + make_interval(secs => $5), $6, \
                 clock_timestamp() + INTERVAL '1 minute', NULL::uuid \
             )",
            &[
                &deployment_token,
                &machine_id,
                &project_id,
                &session_id,
                &LIFETIME,
                &format!("gobby-ix-rotated-{}", Uuid::new_v4().simple()),
            ],
        )?
        .get(0);
    assert_ne!(rotated, role);
    let predecessor = RoleExpiry::read(&mut client, &role)?;
    assert_eq!(
        Some(predecessor.role_until),
        predecessor.drain_deadline,
        "a rotated-out role must expire at its drain deadline"
    );
    RoleExpiry::read(&mut client, &rotated)?.assert_one_lifetime_past_grant(LIFETIME, "rotate");

    // (4) The issue path's own rotation, past the reuse ceiling, does the same.
    // Both columns move together: principal_lifetime_guard refuses a binding whose
    // expires_at is more than 24 hours after its issued_at.
    client.execute(
        "UPDATE gobby_agent_auth.principal_bindings \
         SET issued_at = issued_at - INTERVAL '25 hours', \
             expires_at = expires_at - INTERVAL '25 hours' \
         WHERE role_name::TEXT = $1",
        &[&rotated],
    )?;
    let (successor, reused) = issue(&mut client, LIFETIME)?;
    assert!(!reused);
    assert_ne!(successor, rotated);
    let retired = RoleExpiry::read(&mut client, &rotated)?;
    assert_eq!(
        Some(retired.role_until),
        retired.drain_deadline,
        "an issue-path rotation must expire the predecessor at its drain deadline"
    );
    RoleExpiry::read(&mut client, &successor)?
        .assert_one_lifetime_past_grant(LIFETIME, "issue-path rotation");
    Ok(())
}

/// One machine, project, checkout and session that interactive principals can be issued for,
/// and a fresh deployment token.
fn seed_interactive_scope(client: &mut Client, label: &str) -> anyhow::Result<InteractiveScope> {
    let scope = InteractiveScope {
        machine: Uuid::new_v4(),
        project: Uuid::new_v4(),
        session: Uuid::new_v4(),
        token: format!("ix-{label}-{}", Uuid::new_v4().simple()),
    };
    let owner = Uuid::new_v4();
    client.execute(
        "INSERT INTO users(id, email, name, password_hash) \
         VALUES ($1, $2, 'Schema Interactive', 'test-only')",
        &[&owner, &format!("schema-{label}@example.invalid")],
    )?;
    client.execute(
        "INSERT INTO machines(id, hostname, owner_user_id) VALUES ($1, $2, $3)",
        &[&scope.machine, &format!("schema-{label}"), &owner],
    )?;
    client.execute(
        "INSERT INTO projects(id, name) VALUES ($1, $2)",
        &[&scope.project, &label],
    )?;
    client.execute(
        "INSERT INTO project_checkouts(machine_id, project_id, root_path) VALUES ($1, $2, $3)",
        &[
            &scope.machine,
            &scope.project,
            &format!("/tmp/gobby-ix-{label}"),
        ],
    )?;
    client.execute(
        "INSERT INTO sessions(id, external_id, machine_id, source, project_id) \
         VALUES ($1, $2, $3, 'test', $4)",
        &[
            &scope.session,
            &format!("schema-{label}"),
            &scope.machine,
            &scope.project,
        ],
    )?;
    Ok(scope)
}

struct InteractiveScope {
    machine: Uuid,
    project: Uuid,
    session: Uuid,
    token: String,
}

impl InteractiveScope {
    /// `issue_or_reuse_interactive_principal` with the expiry given as timestamptz text.
    fn issue(
        &self,
        client: &mut Client,
        expires_at: &str,
    ) -> Result<postgres::Row, postgres::Error> {
        client.query_one(
            "SELECT role_name::TEXT, reused \
             FROM gobby_agent_auth.issue_or_reuse_interactive_principal( \
                 $1, $2, $3, $4, $5::text::timestamptz, $6, NULL::uuid \
             )",
            &[
                &self.token,
                &self.machine,
                &self.project,
                &self.session,
                &expires_at,
                &format!("gobby-ix-{}", Uuid::new_v4().simple()),
            ],
        )
    }

    /// `rotate_interactive_principal` with the expiry and drain deadline as timestamptz text.
    fn rotate(
        &self,
        client: &mut Client,
        expires_at: &str,
        drain_until: Option<&str>,
    ) -> Result<postgres::Row, postgres::Error> {
        client.query_one(
            "SELECT role_name::TEXT \
             FROM gobby_agent_auth.rotate_interactive_principal( \
                 $1, $2, $3, $4, $5::text::timestamptz, $6, $7::text::timestamptz, NULL::uuid \
             )",
            &[
                &self.token,
                &self.machine,
                &self.project,
                &self.session,
                &expires_at,
                &format!("gobby-ix-{}", Uuid::new_v4().simple()),
                &drain_until,
            ],
        )
    }
}

/// The database's clock plus `seconds`, as timestamptz text.
fn clock_plus(client: &mut Client, seconds: f64) -> anyhow::Result<String> {
    Ok(client
        .query_one(
            "SELECT (clock_timestamp() + make_interval(secs => $1))::text",
            &[&seconds],
        )?
        .get(0))
}

/// 512's refusal of an expiry or drain deadline that is not a finite future time.
fn assert_expiry_refused(result: Result<postgres::Row, postgres::Error>, what: &str) {
    let error = match result {
        Ok(_) => panic!("{what}: accepted"),
        Err(error) => error,
    };
    let db = error
        .as_db_error()
        .unwrap_or_else(|| panic!("{what}: not a database refusal: {error}"));
    assert_eq!(db.code(), &SqlState::INVALID_PARAMETER_VALUE, "{what}");
    assert_eq!(
        db.message(),
        "managed principal expiry must be in the future",
        "{what}"
    );
}

/// An interactive principal already issued with a finite expiry `soon`, ready to rotate.
fn issued_interactive_scope(
    client: &mut Client,
    label: &str,
) -> anyhow::Result<(InteractiveScope, String)> {
    install_baseline(client)?;
    let scope = seed_interactive_scope(client, label)?;
    let soon = clock_plus(client, 600.0)?;
    scope.issue(client, &soon)?;
    Ok((scope, soon))
}

/// N1a (#27038 5341, migration 513): an interactive principal refuses an infinite expiry.
#[test]
fn interactive_issue_refuses_an_infinite_expiry() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    install_baseline(&mut client)?;
    let scope = seed_interactive_scope(&mut client, "n1a")?;
    assert_expiry_refused(
        scope.issue(&mut client, "infinity"),
        "issue with an infinite expiry",
    );
    Ok(())
}

/// N1b (#27038 5341, migration 513): a rotation refuses an infinite expiry.
#[test]
fn interactive_rotation_refuses_an_infinite_expiry() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    let (scope, _) = issued_interactive_scope(&mut client, "n1b")?;
    let drain = clock_plus(&mut client, 60.0)?;
    assert_expiry_refused(
        scope.rotate(&mut client, "infinity", Some(&drain)),
        "rotate with an infinite expiry",
    );
    Ok(())
}

/// N1c (#27038 5341, migration 513): a rotation refuses a missing drain deadline.
#[test]
fn interactive_rotation_refuses_a_missing_drain_deadline() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    let (scope, soon) = issued_interactive_scope(&mut client, "n1c")?;
    assert_expiry_refused(
        scope.rotate(&mut client, &soon, None),
        "rotate with no drain deadline",
    );
    Ok(())
}

/// N1d (#27038 5341, migration 513): a rotation refuses an infinite drain deadline.
#[test]
fn interactive_rotation_refuses_an_infinite_drain_deadline() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    let (scope, soon) = issued_interactive_scope(&mut client, "n1d")?;
    assert_expiry_refused(
        scope.rotate(&mut client, &soon, Some("infinity")),
        "rotate with an infinite drain deadline",
    );
    Ok(())
}

/// N1e (#27038, a GREEN 5342 row, 23402 (1)): an issue, a reuse and a rotation each refuse a
/// '-infinity' and a past expiry. The `<= clock_timestamp()` check refused both before 513 too.
#[test]
fn interactive_expiry_refuses_negative_infinity_and_the_past() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    let (issued, _) = issued_interactive_scope(&mut client, "n1e")?;
    let fresh = seed_interactive_scope(&mut client, "n1e-fresh")?;
    let past = clock_plus(&mut client, -60.0)?;
    let drain = clock_plus(&mut client, 60.0)?;
    for expiry in ["-infinity", past.as_str()] {
        assert_expiry_refused(
            fresh.issue(&mut client, expiry),
            &format!("issue with expiry {expiry}"),
        );
        assert_expiry_refused(
            issued.issue(&mut client, expiry),
            &format!("reuse with expiry {expiry}"),
        );
        assert_expiry_refused(
            issued.rotate(&mut client, expiry, Some(&drain)),
            &format!("rotate with expiry {expiry}"),
        );
    }
    Ok(())
}

/// N1f (#27038, a GREEN 5342 row, lead 3d29b4c8): a rotation accepts a past drain deadline and
/// clamps it to one second after its own clock, as `GREATEST(requested_drain_until,
/// clock_timestamp() + INTERVAL '1 second')` has done since migration 492. Both the
/// predecessor binding's deadline and its role's `VALID UNTIL` take the clamped value.
#[test]
fn interactive_rotation_clamps_a_past_drain_deadline() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    install_baseline(&mut client)?;
    let scope = seed_interactive_scope(&mut client, "n1f")?;
    let soon = clock_plus(&mut client, 600.0)?;
    let predecessor: String = scope.issue(&mut client, &soon)?.get(0);
    let past = clock_plus(&mut client, -60.0)?;
    let started: f64 = client
        .query_one("SELECT extract(epoch FROM clock_timestamp())::float8", &[])?
        .get(0);
    scope.rotate(&mut client, &soon, Some(&past))?;
    let drained = RoleExpiry::read(&mut client, &predecessor)?;
    let deadline = drained
        .drain_deadline
        .unwrap_or_else(|| panic!("the predecessor has no drain deadline"));
    assert!(
        deadline >= started + 1.0 && deadline < started + 10.0,
        "a past drain deadline is clamped to the rotation's clock + 1 s, got + {} s",
        deadline - started
    );
    assert!(
        (drained.role_until - deadline).abs() < 0.001,
        "the predecessor role's VALID UNTIL is the clamped deadline"
    );
    Ok(())
}

/// R8 (#27038 5341, migration 513): a reuse that asks for an earlier expiry keeps the binding's
/// deadline already issued, so reconciliation does not revoke the generation while a grant
/// issued against it is still valid.
#[test]
fn reuse_with_an_earlier_expiry_is_not_reconciled_early() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    install_baseline(&mut client)?;
    let scope = seed_interactive_scope(&mut client, "prospective")?;

    let first = clock_plus(&mut client, 60.0)?;
    let role: String = scope.issue(&mut client, &first)?.get(0);
    let binding_expiry = |client: &mut Client| -> anyhow::Result<String> {
        Ok(client
            .query_one(
                "SELECT expires_at::text FROM gobby_agent_auth.principal_bindings \
                 WHERE role_name::TEXT = $1",
                &[&role],
            )?
            .get(0))
    };
    let issued = binding_expiry(&mut client)?;

    let earlier = clock_plus(&mut client, 2.0)?;
    let row = scope.issue(&mut client, &earlier)?;
    assert!(row.get::<_, bool>(1), "the principal is reused");
    let captured = binding_expiry(&mut client)?;

    // Past the earlier request, bounded at five seconds, then reconcile.
    let deadline = std::time::Instant::now() + StdDuration::from_secs(5);
    loop {
        let passed: bool = client
            .query_one(
                "SELECT clock_timestamp() > $1::text::timestamptz",
                &[&earlier],
            )?
            .get(0);
        if passed {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the clock passes the earlier request"
        );
    }
    client.execute(
        "SELECT gobby_agent_auth.reconcile_daemon($1)",
        &[&scope.machine],
    )?;

    let revoked: bool = client
        .query_one(
            "SELECT revoked_at IS NOT NULL FROM gobby_agent_auth.principal_bindings \
             WHERE role_name::TEXT = $1",
            &[&role],
        )?
        .get(0);
    assert!(
        !revoked,
        "reconciliation must not revoke a generation whose issued grant is still valid"
    );
    let role_exists: bool = client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_roles WHERE rolname::TEXT = $1)",
            &[&role],
        )?
        .get(0);
    assert!(role_exists, "the role still exists");
    assert_eq!(
        captured, issued,
        "a reuse never moves the binding's expiry earlier than a deadline already issued"
    );
    Ok(())
}

#[test]
fn tool_chat_principal_reads_parent_and_writes_only_its_worktree_overlay() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    install_baseline(&mut client)?;

    let machine_id = Uuid::new_v4();
    let other_machine_id = Uuid::new_v4();
    let owner_user_id = Uuid::new_v4();
    let project_id = Uuid::new_v4();
    let unrelated_project_id = Uuid::new_v4();
    let session_id = Uuid::new_v4();
    let worktree_id = Uuid::new_v4();
    let execution_id = Uuid::new_v4();
    let overlay_project_id = Uuid::parse_str("bee23f80-d127-5e8f-9dd1-30670378e19a")?;
    let password = format!("gobby-schema-rls-{}", Uuid::new_v4().simple());

    client.execute(
        "INSERT INTO users(id, email, name, password_hash) \
         VALUES ($1, 'schema-test@example.invalid', 'Schema Test', 'test-only')",
        &[&owner_user_id],
    )?;
    client.execute(
        "INSERT INTO machines(id, hostname, owner_user_id) \
         VALUES ($1, 'schema-test', $3), ($2, 'other', $3)",
        &[&machine_id, &other_machine_id, &owner_user_id],
    )?;
    client.execute(
        "INSERT INTO projects(id, name) VALUES ($1, 'parent'), ($2, 'unrelated')",
        &[&project_id, &unrelated_project_id],
    )?;
    client.execute(
        "INSERT INTO project_checkouts(machine_id, project_id, root_path) \
         VALUES ($1, $2, '/tmp/gobby-parent'), ($1, $3, '/tmp/unrelated')",
        &[&machine_id, &project_id, &unrelated_project_id],
    )?;
    client.execute(
        "INSERT INTO sessions(id, external_id, machine_id, source, project_id) \
         VALUES ($1, 'schema-tool-chat', $2, 'test', $3)",
        &[&session_id, &machine_id, &project_id],
    )?;
    client.execute(
        "INSERT INTO worktrees( \
             id, project_id, machine_id, branch_name, worktree_path, agent_session_id \
         ) VALUES ($1, $2, $3, 'schema-test', '/tmp/gobby-rls-overlay', $4)",
        &[&worktree_id, &project_id, &machine_id, &session_id],
    )?;

    let role_name: String = client
        .query_one(
            "SELECT role_name::TEXT FROM gobby_agent_auth.issue_tool_principal( \
                 $1, $2, $3, clock_timestamp() + INTERVAL '10 minutes', $4 \
             )",
            &[&execution_id, &session_id, &machine_id, &password],
        )?
        .get(0);
    let bound_overlay_id: Option<Uuid> = client
        .query_one(
            "SELECT code_overlay_project_id FROM gobby_agent_auth.principal_bindings \
             WHERE managed_execution_id = $1",
            &[&execution_id],
        )?
        .get(0);
    assert_eq!(bound_overlay_id, Some(overlay_project_id));

    client.execute(
        "INSERT INTO code_indexed_projects(id) VALUES ($1), ($2)",
        &[&project_id, &unrelated_project_id],
    )?;
    client.execute(
        "INSERT INTO code_indexed_project_states(machine_id, project_id, root_path) \
         VALUES ($1, $2, '/tmp/gobby-parent'), ($3, $2, '/tmp/gobby-parent')",
        &[&machine_id, &project_id, &other_machine_id],
    )?;
    client.execute(
        "INSERT INTO code_indexed_files( \
             id, project_id, file_path, language, content_hash \
         ) VALUES ($1, $2, 'parent.rs', 'rust', 'parent'), \
                  ($3, $2, 'other-machine.rs', 'rust', 'other')",
        &[&Uuid::new_v4(), &project_id, &Uuid::new_v4()],
    )?;
    client.execute(
        "INSERT INTO code_indexed_file_states(machine_id, project_id, file_path, content_hash) \
         VALUES ($1, $2, 'parent.rs', 'parent'), \
                ($3, $2, 'other-machine.rs', 'other')",
        &[&machine_id, &project_id, &other_machine_id],
    )?;
    client.execute(
        "INSERT INTO code_indexed_projects(id) VALUES ($1)",
        &[&overlay_project_id],
    )?;
    for source_id in [project_id, overlay_project_id, unrelated_project_id] {
        client.execute(
            "INSERT INTO code_indexed_files(id, project_id, file_path, language, content_hash) \
             VALUES ($1, $2, 'pin.rs', 'rust', 'pin')",
            &[&Uuid::new_v4(), &source_id],
        )?;
    }

    let validation = match database.connect_as(&role_name, &password) {
        Ok(mut scoped) => (|| -> anyhow::Result<()> {
            let revision: i64 = scoped
                .query_one("SELECT revision FROM config_state WHERE id = true", &[])?
                .get(0);
            assert_eq!(
                revision, 0,
                "scoped gcode principal must read config revision"
            );
            let parent_exists: bool = scoped
                .query_one(
                    "SELECT EXISTS( \
                         SELECT 1 FROM code_indexed_file_states \
                         WHERE machine_id = $1 AND project_id = $2 \
                     )",
                    &[&machine_id, &project_id],
                )?
                .get(0);
            assert!(parent_exists, "spawn preflight must see the parent index");
            let visible_parent_states: i64 = scoped
                .query_one(
                    "SELECT count(*) FROM code_indexed_file_states WHERE project_id = $1",
                    &[&project_id],
                )?
                .get(0);
            assert_eq!(
                visible_parent_states, 2,
                "content GC must see parent file references on every machine"
            );

            let foreign_visible: i64 = scoped
                .query_one(
                    "SELECT count(*) FROM code_indexed_files WHERE project_id = $1",
                    &[&unrelated_project_id],
                )?
                .get(0);
            assert_eq!(foreign_visible, 0, "foreign pin source must be invisible");
            let insert_pin = "INSERT INTO code_overlay_pins( \
                machine_id, overlay_project_id, file_path, source_project_id, content_hash \
                ) VALUES ($1, $2, 'pin.rs', $3, 'pin')";
            let error = scoped
                .execute(
                    insert_pin,
                    &[&machine_id, &overlay_project_id, &unrelated_project_id],
                )
                .expect_err("pinning a known foreign source must fail RLS before FK admission");
            assert_eq!(error.code(), Some(&SqlState::INSUFFICIENT_PRIVILEGE));
            for source_id in [project_id, overlay_project_id] {
                assert_eq!(
                    scoped.execute(insert_pin, &[&machine_id, &overlay_project_id, &source_id])?,
                    1,
                    "parent and frozen overlay sources must be pinnable",
                );
                let error = scoped
                    .execute(
                        "UPDATE code_overlay_pins SET source_project_id = $1 \
                         WHERE machine_id = $2 AND overlay_project_id = $3 AND file_path = 'pin.rs'",
                        &[&unrelated_project_id, &machine_id, &overlay_project_id],
                    )
                    .expect_err("changing a pin to a known foreign source must fail RLS");
                assert_eq!(error.code(), Some(&SqlState::INSUFFICIENT_PRIVILEGE));
                let stored_source: Uuid = scoped
                    .query_one("SELECT source_project_id FROM code_overlay_pins", &[])?
                    .get(0);
                assert_eq!(
                    stored_source, source_id,
                    "rejected source update must leave pin intact"
                );
                scoped.execute("DELETE FROM code_overlay_pins", &[])?;
            }
            for (pin_machine, pin_overlay) in [
                (other_machine_id, overlay_project_id),
                (machine_id, unrelated_project_id),
            ] {
                let error = scoped
                    .execute(insert_pin, &[&pin_machine, &pin_overlay, &project_id])
                    .expect_err("pin destination machine and overlay must stay fenced");
                assert_eq!(error.code(), Some(&SqlState::INSUFFICIENT_PRIVILEGE));
            }
            scoped.execute(
                "INSERT INTO code_indexed_project_states( \
                     machine_id, project_id, root_path, total_files, total_symbols \
                 ) VALUES ($1, $2, '/tmp/gobby-rls-overlay', 1, 0)",
                &[&machine_id, &overlay_project_id],
            )?;
            let visible_projects: i64 = scoped
                .query_one("SELECT count(*) FROM code_indexed_projects", &[])?
                .get(0);
            assert_eq!(
                visible_projects, 2,
                "only parent and overlay must be readable"
            );

            assert_eq!(
                scoped.execute(
                    "UPDATE code_indexed_projects SET updated_at = NOW() WHERE id = $1",
                    &[&project_id],
                )?,
                0,
                "isolated principal must not update parent facts",
            );
            assert_eq!(
                scoped.execute(
                    "DELETE FROM code_indexed_projects WHERE id = $1",
                    &[&project_id]
                )?,
                0,
                "isolated principal must not delete parent facts",
            );
            let other_overlay_id = Uuid::new_v4();
            let error = scoped
                .execute(
                    "INSERT INTO code_indexed_projects(id) VALUES ($1)",
                    &[&other_overlay_id],
                )
                .expect_err("writes to another overlay must fail RLS");
            assert_eq!(error.code(), Some(&SqlState::INSUFFICIENT_PRIVILEGE));
            let error = scoped
                .execute(
                    "UPDATE code_indexed_project_states SET machine_id = $1 \
                     WHERE machine_id = $2 AND project_id = $3",
                    &[&other_machine_id, &machine_id, &overlay_project_id],
                )
                .expect_err("overlay writes for another machine must fail RLS");
            assert_eq!(error.code(), Some(&SqlState::INSUFFICIENT_PRIVILEGE));
            Ok(())
        })(),
        Err(error) => Err(error.into()),
    };

    let revoke_result = client.query_one(
        "SELECT gobby_agent_auth.revoke_principal($1, 1)",
        &[&execution_id],
    );
    validation?;
    revoke_result?;
    assert_gcode_rls_policies(&mut client)?;
    Ok(())
}

#[test]
fn tool_chat_principal_binding_handles_clone_parent_and_ambiguous_workspaces() -> anyhow::Result<()>
{
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    install_baseline(&mut client)?;

    let owner_user_id = Uuid::new_v4();
    let machine_id = Uuid::new_v4();
    let project_id = Uuid::new_v4();
    let clone_session_id = Uuid::new_v4();
    let parent_session_id = Uuid::new_v4();
    let ambiguous_session_id = Uuid::new_v4();
    client.execute(
        "INSERT INTO users(id, email, name, password_hash) \
         VALUES ($1, 'tool-binding@example.invalid', 'Tool Binding', 'test-only')",
        &[&owner_user_id],
    )?;
    client.execute(
        "INSERT INTO machines(id, hostname, owner_user_id) VALUES ($1, 'tool-binding', $2)",
        &[&machine_id, &owner_user_id],
    )?;
    client.execute(
        "INSERT INTO projects(id, name) VALUES ($1, 'tool-binding')",
        &[&project_id],
    )?;
    client.execute(
        "INSERT INTO project_checkouts(machine_id, project_id, root_path) \
         VALUES ($1, $2, '/tmp/gobby-tool-binding')",
        &[&machine_id, &project_id],
    )?;
    client.execute(
        "INSERT INTO sessions(id, external_id, machine_id, source, project_id) VALUES \
             ($1, 'tool-clone', $4, 'test', $5), \
             ($2, 'tool-parent', $4, 'test', $5), \
             ($3, 'tool-ambiguous', $4, 'test', $5)",
        &[
            &clone_session_id,
            &parent_session_id,
            &ambiguous_session_id,
            &machine_id,
            &project_id,
        ],
    )?;
    client.execute(
        "INSERT INTO clones( \
             id, project_id, machine_id, branch_name, clone_path, agent_session_id \
         ) VALUES ($1, $2, $3, 'clone', '/tmp/gobby-tool-clone', $4), \
                  ($5, $2, $3, 'ambiguous-clone', '/tmp/gobby-ambiguous-clone', $6)",
        &[
            &Uuid::new_v4(),
            &project_id,
            &machine_id,
            &clone_session_id,
            &Uuid::new_v4(),
            &ambiguous_session_id,
        ],
    )?;
    client.execute(
        "INSERT INTO worktrees( \
             id, project_id, machine_id, branch_name, worktree_path, agent_session_id \
         ) VALUES ($1, $2, $3, 'ambiguous-worktree', '/tmp/gobby-ambiguous-worktree', $4)",
        &[
            &Uuid::new_v4(),
            &project_id,
            &machine_id,
            &ambiguous_session_id,
        ],
    )?;

    let clone_execution_id = Uuid::new_v4();
    let clone_password = format!("gobby-tool-clone-{}", Uuid::new_v4().simple());
    client.query_one(
        "SELECT role_name FROM gobby_agent_auth.issue_tool_principal( \
             $1, $2, $3, clock_timestamp() + INTERVAL '10 minutes', $4 \
         )",
        &[
            &clone_execution_id,
            &clone_session_id,
            &machine_id,
            &clone_password,
        ],
    )?;
    let clone_overlay: Option<Uuid> = client
        .query_one(
            "SELECT code_overlay_project_id FROM gobby_agent_auth.principal_bindings \
             WHERE managed_execution_id = $1",
            &[&clone_execution_id],
        )?
        .get(0);
    let expected_clone_overlay: Uuid = client
        .query_one(
            "SELECT gobby_agent_auth.code_index_project_id('/tmp/gobby-tool-clone')",
            &[],
        )?
        .get(0);
    assert_eq!(clone_overlay, Some(expected_clone_overlay));
    client.query_one(
        "SELECT gobby_agent_auth.revoke_principal($1, 1)",
        &[&clone_execution_id],
    )?;

    let parent_execution_id = Uuid::new_v4();
    let parent_password = format!("gobby-tool-parent-{}", Uuid::new_v4().simple());
    client.query_one(
        "SELECT role_name FROM gobby_agent_auth.issue_tool_principal( \
             $1, $2, $3, clock_timestamp() + INTERVAL '10 minutes', $4 \
         )",
        &[
            &parent_execution_id,
            &parent_session_id,
            &machine_id,
            &parent_password,
        ],
    )?;
    let parent_overlay: Option<Uuid> = client
        .query_one(
            "SELECT code_overlay_project_id FROM gobby_agent_auth.principal_bindings \
             WHERE managed_execution_id = $1",
            &[&parent_execution_id],
        )?
        .get(0);
    assert_eq!(parent_overlay, None);
    client.query_one(
        "SELECT gobby_agent_auth.revoke_principal($1, 1)",
        &[&parent_execution_id],
    )?;

    let ambiguous_error = client
        .query_one(
            "SELECT role_name FROM gobby_agent_auth.issue_tool_principal( \
                 $1, $2, $3, clock_timestamp() + INTERVAL '10 minutes', $4 \
             )",
            &[
                &Uuid::new_v4(),
                &ambiguous_session_id,
                &machine_id,
                &format!("gobby-tool-ambiguous-{}", Uuid::new_v4().simple()),
            ],
        )
        .expect_err("multiple session workspaces must fail closed");
    assert_eq!(ambiguous_error.code(), Some(&SqlState::CHECK_VIOLATION));
    Ok(())
}

#[test]
fn tool_chat_overlay_migration_converges_a_database_missing_the_issuer_grants() -> anyhow::Result<()>
{
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    install_baseline(&mut client)?;
    let migration = MIGRATIONS
        .iter()
        .find(|candidate| candidate.version == 432)
        .expect("migration 432 must stay registered");
    // Reconstruct the five-argument issuer this historical migration repairs.
    // Later caller-root issuance replaces it with a six-argument function.
    client.batch_execute(
        "DROP FUNCTION gobby_agent_auth.issue_tool_principal(\
             uuid, uuid, uuid, timestamp with time zone, text, text)",
    )?;
    client.batch_execute(migration.sql)?;
    client.batch_execute(
        "ALTER FUNCTION gobby_agent_auth.issue_tool_principal(\
             uuid, uuid, uuid, timestamp with time zone, text) OWNER TO gobby_agent_issuer; \
         REVOKE ALL ON FUNCTION gobby_agent_auth.issue_tool_principal(\
             uuid, uuid, uuid, timestamp with time zone, text) FROM PUBLIC; \
         GRANT EXECUTE ON FUNCTION gobby_agent_auth.issue_tool_principal(\
             uuid, uuid, uuid, timestamp with time zone, text) TO gobby_daemon_runtime",
    )?;

    let owner_user_id = Uuid::new_v4();
    let machine_id = Uuid::new_v4();
    let project_id = Uuid::new_v4();
    let session_id = Uuid::new_v4();
    client.execute(
        "INSERT INTO users(id, email, name, password_hash) \
         VALUES ($1, 'overlay-converge@example.invalid', 'Overlay Converge', 'test-only')",
        &[&owner_user_id],
    )?;
    client.execute(
        "INSERT INTO machines(id, hostname, owner_user_id) VALUES ($1, 'overlay-converge', $2)",
        &[&machine_id, &owner_user_id],
    )?;
    client.execute(
        "INSERT INTO projects(id, name) VALUES ($1, 'overlay-converge')",
        &[&project_id],
    )?;
    client.execute(
        "INSERT INTO project_checkouts(machine_id, project_id, root_path) \
         VALUES ($1, $2, '/tmp/gobby-overlay-converge')",
        &[&machine_id, &project_id],
    )?;
    client.execute(
        "INSERT INTO sessions(id, external_id, machine_id, source, project_id) \
         VALUES ($1, 'overlay-converge', $2, 'test', $3)",
        &[&session_id, &machine_id, &project_id],
    )?;
    client.execute(
        "INSERT INTO worktrees( \
             id, project_id, machine_id, branch_name, worktree_path, agent_session_id \
         ) VALUES ($1, $2, $3, 'converge', '/tmp/gobby-overlay-worktree', $4)",
        &[&Uuid::new_v4(), &project_id, &machine_id, &session_id],
    )?;

    // The migration restates what baseline@420 already expresses, so re-running it
    // against a fresh database must leave the function definition untouched.
    let definition_before = tool_principal_definition(&mut client)?;
    client.batch_execute(migration.sql)?;
    assert_eq!(tool_principal_definition(&mut client)?, definition_before);

    // #20664 granted the issuer the `agent_session_id` column its workspace lookup
    // reads. A database migrated before that commit never received the grant, so
    // the SECURITY DEFINER body cannot see the session's isolation workspace.
    client.batch_execute(
        "REVOKE SELECT(agent_session_id) ON TABLE worktrees FROM gobby_agent_issuer; \
         REVOKE SELECT(agent_session_id) ON TABLE clones FROM gobby_agent_issuer;",
    )?;
    let stale_error = issue_tool_principal(&mut client, session_id, machine_id)
        .expect_err("a stale database cannot read the workspace it must bind");
    assert_eq!(stale_error.code(), Some(&SqlState::INSUFFICIENT_PRIVILEGE));

    client.batch_execute(migration.sql)?;
    let execution_id = issue_tool_principal(&mut client, session_id, machine_id)?;
    let overlay: Option<Uuid> = client
        .query_one(
            "SELECT code_overlay_project_id FROM gobby_agent_auth.principal_bindings \
             WHERE managed_execution_id = $1",
            &[&execution_id],
        )?
        .get(0);
    let expected_overlay: Uuid = client
        .query_one(
            "SELECT gobby_agent_auth.code_index_project_id('/tmp/gobby-overlay-worktree')",
            &[],
        )?
        .get(0);
    assert_eq!(overlay, Some(expected_overlay));
    Ok(())
}

fn tool_principal_definition(client: &mut Client) -> anyhow::Result<String> {
    Ok(client
        .query_one(
            "SELECT pg_get_functiondef( \
                 'gobby_agent_auth.issue_tool_principal(uuid, uuid, uuid, \
                  timestamptz, text)'::regprocedure \
             )",
            &[],
        )?
        .get(0))
}

fn issue_tool_principal(
    client: &mut Client,
    session_id: Uuid,
    machine_id: Uuid,
) -> Result<Uuid, postgres::Error> {
    let execution_id = Uuid::new_v4();
    client.query_one(
        "SELECT role_name FROM gobby_agent_auth.issue_tool_principal( \
             $1, $2, $3, clock_timestamp() + INTERVAL '10 minutes', $4 \
         )",
        &[
            &execution_id,
            &session_id,
            &machine_id,
            &format!("gobby-tool-converge-{}", Uuid::new_v4().simple()),
        ],
    )?;
    Ok(execution_id)
}

#[test]
fn config_revision_baseline_is_nondestructive() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::new(&mut client, "public")?.apply()?;
    client.execute(
        "INSERT INTO config_store(key, value) VALUES ('stable.key', 'stable')",
        &[],
    )?;

    let first = SchemaRunner::new(&mut client, "public")?.apply()?;
    let second = SchemaRunner::new(&mut client, "public")?.apply()?;

    assert!(!first.baseline_applied);
    assert!(!second.baseline_applied);
    let value: String = client
        .query_one(
            "SELECT value FROM config_store WHERE key = 'stable.key'",
            &[],
        )?
        .get(0);
    assert_eq!(value, "stable");
    Ok(())
}

#[test]
fn task_state_migration_preserves_close_reasons_and_rebuckets() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    let migration_index = MIGRATIONS
        .iter()
        .position(|migration| migration.version == 477)
        .expect("task state migration");
    SchemaRunner::with_migrations_for_test(&mut client, "public", &MIGRATIONS[..migration_index])?
        .apply()?;
    let project_id = Uuid::new_v4();
    client.execute(
        "INSERT INTO projects(id, name) VALUES ($1, 'task state migration')",
        &[&project_id],
    )?;
    let reasons = [
        (None, "done"),
        (Some("completed"), "done"),
        (Some("already_implemented"), "done"),
        (Some("obsolete"), "moot"),
        (Some("duplicate"), "superseded"),
        (Some("wont_fix"), "wont_do"),
        (Some("out_of_repo"), "wont_do"),
        (Some("Original narrative close summary"), "done"),
    ];
    let task_ids: Vec<Uuid> = reasons.iter().map(|_| Uuid::new_v4()).collect();
    for (task_id, (reason, _)) in task_ids.iter().zip(reasons) {
        client.execute(
            "INSERT INTO tasks(id, project_id, title, validation_criteria, closed_at, closed_reason) \
             VALUES ($1, $2, 'historical closure', 'history survives', now(), $3)",
            &[task_id, &project_id, &reason],
        )?;
    }
    let open_task = Uuid::new_v4();
    let human_task = Uuid::new_v4();
    for (task_id, labels) in [
        (open_task, "[]"),
        (human_task, "[\"awaiting-human-review\"]"),
    ] {
        client.execute(
            "INSERT INTO tasks(id, project_id, title, validation_criteria, labels) \
             VALUES ($1, $2, 'open work', 'state agrees', $3::text::jsonb)",
            &[&task_id, &project_id, &labels],
        )?;
    }

    SchemaRunner::new(&mut client, "public")?.apply()?;
    for (task_id, (original, expected)) in task_ids.iter().zip(reasons) {
        let row = client.query_one(
            "SELECT closed_reason, state_bucket FROM tasks WHERE id = $1",
            &[task_id],
        )?;
        assert_eq!(row.get::<_, String>(0), expected);
        assert_eq!(row.get::<_, String>(1), "closed");
        let body: String = client
            .query_one(
                "SELECT body FROM task_comments WHERE task_id = $1 AND author = 'migration:477'",
                &[task_id],
            )?
            .get(0);
        let snapshot: serde_json::Value = serde_json::from_str(&body)?;
        assert_eq!(snapshot["kind"], "legacy_close_reason_snapshot");
        assert_eq!(snapshot["closed_reason"], serde_json::json!(original));
    }
    for (task_id, expected) in [(open_task, "open"), (human_task, "needs_human")] {
        let bucket: String = client
            .query_one("SELECT state_bucket FROM tasks WHERE id = $1", &[&task_id])?
            .get(0);
        assert_eq!(bucket, expected);
    }
    assert_eq!(
        SchemaRunner::new(&mut client, "public")?
            .apply()?
            .migrations_applied,
        0
    );
    let snapshots: i64 = client
        .query_one(
            "SELECT count(*) FROM task_comments WHERE author = 'migration:477'",
            &[],
        )?
        .get(0);
    assert_eq!(snapshots, i64::try_from(reasons.len())?);
    Ok(())
}

#[test]
fn review_epoch_migration_preserves_history_and_resets_open_tasks() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    let migration_index = MIGRATIONS
        .iter()
        .position(|migration| migration.version == 476)
        .expect("review epoch migration");
    SchemaRunner::with_migrations_for_test(&mut client, "public", &MIGRATIONS[..migration_index])?
        .apply()?;
    let project_id = Uuid::new_v4();
    let open_task = Uuid::new_v4();
    let closed_task = Uuid::new_v4();
    let review_id = Uuid::new_v4();
    client.execute(
        "INSERT INTO projects(id, name) VALUES ($1, 'review migration')",
        &[&project_id],
    )?;
    for (task_id, closed) in [(open_task, false), (closed_task, true)] {
        client.execute(
            "INSERT INTO tasks(id, project_id, title, validation_criteria, validation_status, \
             validation_feedback, validation_fail_count, closed_at, closed_commit_sha) \
             VALUES ($1, $2, 'historical review', 'evidence survives', 'invalid', \
             'original feedback', 2, CASE WHEN $3 THEN now() ELSE NULL END, \
             CASE WHEN $3 THEN 'historical-commit' ELSE NULL END)",
            &[&task_id, &project_id, &closed],
        )?;
    }
    client.execute(
        "INSERT INTO task_close_reviews(id, task_id, task_ref, caller_session_id, \
         close_arguments, review_fingerprint, evidence_fingerprint, status, result_payload) \
         VALUES ($1, $2, '#historical', $3, '{}', 'review', 'evidence', 'invalid', \
         '{\"validation_status\":\"invalid\",\"feedback\":\"original payload\"}')",
        &[&review_id, &closed_task, &Uuid::new_v4()],
    )?;
    let before: String = client
        .query_one(
            "SELECT row_to_json(r)::text FROM task_close_reviews r WHERE id = $1",
            &[&review_id],
        )?
        .get(0);

    SchemaRunner::new(&mut client, "public")?.apply()?;
    let archived: String = client
        .query_one(
            "SELECT row_to_json(r)::text FROM task_close_review_history r WHERE id = $1",
            &[&review_id],
        )?
        .get(0);
    assert_eq!(archived, before);
    for (task_id, expected_status, expected_count) in
        [(open_task, "pending", 0), (closed_task, "invalid", 2)]
    {
        let row = client.query_one(
            "SELECT review_status, review_feedback, review_fail_count, review_epoch, closed_commit_sha \
             FROM tasks WHERE id = $1",
            &[&task_id],
        )?;
        assert_eq!(row.get::<_, String>(0), expected_status);
        assert_eq!(row.get::<_, i32>(2), expected_count);
        assert_eq!(row.get::<_, i32>(3), 1);
        assert_eq!(
            row.get::<_, Option<String>>(1).as_deref(),
            (task_id == closed_task).then_some("original feedback")
        );
        assert_eq!(
            row.get::<_, Option<String>>(4).as_deref(),
            (task_id == closed_task).then_some("historical-commit")
        );
        let snapshot: String = client
            .query_one(
                "SELECT body FROM task_comments WHERE task_id = $1 AND author = 'migration:476'",
                &[&task_id],
            )?
            .get(0);
        let snapshot: serde_json::Value = serde_json::from_str(&snapshot)?;
        assert_eq!(snapshot["kind"], "legacy_review_snapshot");
        assert_eq!(snapshot["epoch"], 0);
        assert_eq!(snapshot["status"], "invalid");
        assert_eq!(snapshot["feedback"], "original feedback");
        assert_eq!(snapshot["fail_count"], 2);
    }
    let old_table: bool = client
        .query_one("SELECT to_regclass('task_close_reviews') IS NOT NULL", &[])?
        .get(0);
    assert!(!old_table);
    for (privilege, expected) in [
        ("SELECT", true),
        ("INSERT", false),
        ("UPDATE", false),
        ("DELETE", false),
    ] {
        let granted: bool = client.query_one(
            "SELECT has_table_privilege('gobby_daemon_runtime', 'task_close_review_history', $1)",
            &[&privilege],
        )?.get(0);
        assert_eq!(granted, expected, "historical table privilege {privilege}");
    }
    assert_eq!(
        SchemaRunner::new(&mut client, "public")?
            .apply()?
            .migrations_applied,
        0
    );
    let snapshots: i64 = client
        .query_one(
            "SELECT count(*) FROM task_comments WHERE author = 'migration:476'",
            &[],
        )?
        .get(0);
    assert_eq!(snapshots, 2);
    Ok(())
}

#[test]
fn task_policy_migration_preserves_legacy_criteria_and_allows_optional_metadata()
-> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    let migration_index = MIGRATIONS
        .iter()
        .position(|migration| migration.version == 476)
        .expect("review epoch migration");
    SchemaRunner::with_migrations_for_test(&mut client, "public", &MIGRATIONS[..migration_index])?
        .apply()?;
    let project_id = Uuid::new_v4();
    let open_task = Uuid::new_v4();
    let closed_task = Uuid::new_v4();
    client.execute(
        "INSERT INTO projects(id, name) VALUES ($1, 'legacy criteria')",
        &[&project_id],
    )?;
    // These rows predate required criteria; the NOT VALID check never validated them.
    client.batch_execute("ALTER TABLE tasks DROP CONSTRAINT tasks_require_validation_criteria")?;
    client.execute(
        "INSERT INTO tasks(id, project_id, title, task_type, validation_criteria) \
         VALUES ($1, $2, 'legacy open', 'task', NULL)",
        &[&open_task, &project_id],
    )?;
    client.execute(
        "INSERT INTO tasks(id, project_id, title, task_type, validation_criteria, closed_at, \
         closed_reason) VALUES ($1, $2, 'legacy closed', 'task', '  ', now(), 'completed')",
        &[&closed_task, &project_id],
    )?;
    client.batch_execute(
        "ALTER TABLE tasks ADD CONSTRAINT tasks_require_validation_criteria CHECK \
         (((task_type = 'epic'::text) OR (NULLIF(btrim(validation_criteria), ''::text) \
         IS NOT NULL))) NOT VALID",
    )?;

    SchemaRunner::new(&mut client, "public")?.apply()?;
    for (task_id, criteria, reason, bucket) in [
        (open_task, None, None, "open"),
        (closed_task, Some("  "), Some("done"), "closed"),
    ] {
        let row = client.query_one(
            "SELECT validation_criteria, review_status, closed_reason, state_bucket \
             FROM tasks WHERE id = $1",
            &[&task_id],
        )?;
        assert_eq!(row.get::<_, Option<String>>(0).as_deref(), criteria);
        assert_eq!(row.get::<_, String>(1), "pending");
        assert_eq!(row.get::<_, Option<String>>(2).as_deref(), reason);
        assert_eq!(row.get::<_, String>(3), bucket);
    }
    let constraints = client.query(
        "SELECT conname FROM pg_constraint \
         WHERE conrelid = 'tasks'::regclass AND conname = 'tasks_require_validation_criteria'",
        &[],
    )?;
    assert!(constraints.is_empty());
    client.execute(
        "INSERT INTO tasks(id, project_id, title, task_type) VALUES ($1, $2, 'new', 'task')",
        &[&Uuid::new_v4(), &project_id],
    )?;
    let served_task = Uuid::new_v4();
    client.execute(
        "INSERT INTO tasks(id, project_id, title, task_type, closed_at, closed_reason) \
         VALUES ($1, $2, 'cake served', 'task', now(), 'served')",
        &[&served_task, &project_id],
    )?;
    let reason: String = client
        .query_one(
            "SELECT closed_reason FROM tasks WHERE id = $1",
            &[&served_task],
        )?
        .get(0);
    assert_eq!(reason, "served");
    for invalid in ["".to_owned(), "  ".to_owned(), "x".repeat(121)] {
        let error = client
            .execute(
                "UPDATE tasks SET closed_reason = $1 WHERE id = $2",
                &[&invalid, &served_task],
            )
            .expect_err("closed tasks require bounded, nonblank reason text");
        assert_eq!(
            error.code(),
            Some(&postgres::error::SqlState::CHECK_VIOLATION)
        );
    }
    SchemaRunner::new(&mut client, "public")?.verify()?;
    Ok(())
}

#[test]
fn first_released_runbook_receipts_still_verify() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    install_baseline(&mut client)?;
    // The receipts the first 476/477 release recorded, before the legacy-criteria fix.
    for (version, checksum) in [
        (
            476,
            "312351fc7cd41c66d8cc3c35d9db9c06e25e09accf1faf96080cc0758754b041",
        ),
        (
            477,
            "5898d9726be534c13aa9d0764188918b38a8b37288738f21a106fdff84f0e099",
        ),
    ] {
        client.execute(
            "UPDATE schema_migrations SET checksum=$1 WHERE version=$2",
            &[&checksum, &version],
        )?;
    }
    let report = SchemaRunner::new(&mut client, "public")?.apply()?;
    assert!(!report.baseline_applied);
    assert_eq!(report.migrations_applied, 0);
    SchemaRunner::new(&mut client, "public")?.verify()?;
    Ok(())
}

#[test]
fn retired_task_validation_config_is_removed_on_upgrade() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    let migration_index = MIGRATIONS
        .iter()
        .position(|migration| migration.version == 473)
        .expect("retired task validation config migration");
    SchemaRunner::with_migrations_for_test(&mut client, "public", &MIGRATIONS[..migration_index])?
        .apply()?;
    for key in [
        "gobby-tasks.validation.close_review_max_concurrency_per_project",
        "gobby-tasks.validation.close_review_min_severity",
        "gobby-tasks.validation.close_review_prompt_max_chars",
        "gobby-tasks.validation.close_review_validator_timeout_seconds",
        "gobby-tasks.validation.criteria_system_prompt",
    ] {
        client.execute(
            "INSERT INTO config_store(key, value) VALUES ($1, 'null')",
            &[&key],
        )?;
    }
    for key in [
        "gobby-tasks.validation.candidates",
        "session_feedback.review.candidates",
    ] {
        client.execute(
            "INSERT INTO config_store(key, value) VALUES ($1, '[\"claude/sonnet\"]')",
            &[&key],
        )?;
    }
    let before: i64 = client
        .query_one("SELECT revision FROM config_state WHERE id = true", &[])?
        .get(0);

    assert_eq!(
        SchemaRunner::new(&mut client, "public")?
            .apply()?
            .migrations_applied,
        MIGRATIONS.len() - migration_index
    );
    let remaining: Vec<String> = client
        .query("SELECT key FROM config_store ORDER BY key", &[])?
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(
        remaining,
        [
            "gobby-tasks.validation.candidates",
            "session_feedback.review.candidates"
        ]
    );
    let after: i64 = client
        .query_one("SELECT revision FROM config_state WHERE id = true", &[])?
        .get(0);
    assert_eq!(after, before + 1);
    assert_eq!(
        SchemaRunner::new(&mut client, "public")?
            .apply()?
            .migrations_applied,
        0
    );
    Ok(())
}

#[test]
fn build_and_stage_retirement_rebuckets_tasks_and_drops_tables() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    let migration_index = MIGRATIONS
        .iter()
        .position(|migration| migration.version == 472)
        .expect("build retirement migration");
    SchemaRunner::with_migrations_for_test(&mut client, "public", &MIGRATIONS[..migration_index])?
        .apply()?;
    let project_id = Uuid::new_v4();
    let task_id = Uuid::new_v4();
    client.execute(
        "INSERT INTO projects(id, name) VALUES ($1, 'build retirement')",
        &[&project_id],
    )?;
    client.execute(
        "INSERT INTO tasks(id, project_id, title, validation_criteria) \
         VALUES ($1, $2, 'retire build', 'stage state is retired')",
        &[&task_id, &project_id],
    )?;
    client.execute(
        "INSERT INTO task_stage_states(task_id, stage_name, position, state) \
         VALUES ($1, 'development', 1, 'in_progress')",
        &[&task_id],
    )?;
    let before: String = client
        .query_one("SELECT state_bucket FROM tasks WHERE id = $1", &[&task_id])?
        .get(0);
    assert_eq!(before, "in_progress");

    // Stop at 472 so later bucket migrations cannot mask its contract.
    let through_retirement = &MIGRATIONS[..=migration_index];
    SchemaRunner::with_migrations_for_test(&mut client, "public", through_retirement)?.apply()?;
    for table in [
        "task_stage_states",
        "task_type_default_stages",
        "task_stages_registry",
        "build_history_events",
        "build_runs",
        "build_profiles",
    ] {
        let exists: bool = client
            .query_one("SELECT to_regclass($1) IS NOT NULL", &[&table])?
            .get(0);
        assert!(!exists, "retired table {table} remains");
    }
    for column in [
        "allow_automation",
        "unattended",
        "checkout_mode",
        "dispatch_failure_count",
    ] {
        let exists: bool = client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM information_schema.columns \
             WHERE table_schema = 'public' AND table_name = 'tasks' AND column_name = $1)",
                &[&column],
            )?
            .get(0);
        assert!(!exists, "retired tasks column {column} remains");
    }
    let stage_function: bool = client
        .query_one(
            "SELECT to_regprocedure('refresh_task_state_bucket_from_stage()') IS NOT NULL",
            &[],
        )?
        .get(0);
    assert!(!stage_function);
    let after: String = client
        .query_one("SELECT state_bucket FROM tasks WHERE id = $1", &[&task_id])?
        .get(0);
    assert_eq!(after, "ready");
    let invalid_bucket = client
        .execute(
            "UPDATE tasks SET state_bucket = 'in_progress' WHERE id = $1",
            &[&task_id],
        )
        .expect_err("retired stage buckets must fail the replacement constraint");
    assert_eq!(invalid_bucket.code(), Some(&SqlState::CHECK_VIOLATION));

    let run_binding: bool = client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM information_schema.columns \
         WHERE table_schema = 'public' AND table_name = 'plan_review_evidence' \
         AND column_name = 'dispatch_run_id')",
            &[],
        )?
        .get(0);
    assert!(!run_binding);
    for constraint in [
        "plan_review_evidence_bound_lease_cleared",
        "plan_review_evidence_static_binding",
    ] {
        let exists: bool = client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_constraint \
             WHERE conrelid = 'plan_review_evidence'::regclass AND conname = $1)",
                &[&constraint],
            )?
            .get(0);
        assert!(
            exists,
            "static binding constraint {constraint} must survive"
        );
    }
    for table in ["task_lifecycle_events", "task_dispatch_mutex"] {
        let exists: bool = client
            .query_one("SELECT to_regclass($1) IS NOT NULL", &[&table])?
            .get(0);
        assert!(exists, "shared table {table} must survive");
    }
    for (mutation, bucket) in [
        ("escalated_at = now(), is_escalated = true", "escalated"),
        ("closed_at = now()", "closed"),
    ] {
        client.execute(
            &format!("UPDATE tasks SET {mutation} WHERE id = $1"),
            &[&task_id],
        )?;
        let observed: String = client
            .query_one("SELECT state_bucket FROM tasks WHERE id = $1", &[&task_id])?
            .get(0);
        assert_eq!(observed, bucket);
    }
    assert_eq!(
        SchemaRunner::with_migrations_for_test(&mut client, "public", through_retirement)?
            .apply()?
            .migrations_applied,
        0
    );
    Ok(())
}

#[test]
fn checkout_mode_migration_preserves_modes_and_agent_settings() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    let migration_index = MIGRATIONS
        .iter()
        .position(|migration| migration.version == 460)
        .expect("checkout mode migration must stay registered");
    SchemaRunner::with_migrations_for_test(&mut client, "public", &MIGRATIONS[..migration_index])?
        .apply()?;
    let project_id = Uuid::new_v4();
    client.execute(
        "INSERT INTO projects(id, name) VALUES ($1, 'checkout mode migration')",
        &[&project_id],
    )?;
    for mode in ["none", "worktree", "clone"] {
        client.execute(
            "INSERT INTO tasks(id, project_id, title, isolation, validation_criteria) \
             VALUES ($1, $2, $3, $3, 'migration preserves checkout mode')",
            &[&Uuid::new_v4(), &project_id, &mode],
        )?;
        client.execute(
            "INSERT INTO build_profiles(id, name, display_label, description, source, isolation) \
             VALUES ($1, $2, $2, 'migration test', 'installed', $2)",
            &[&Uuid::new_v4(), &mode],
        )?;
    }
    for mode in ["none", "worktree", "clone", "inherit"] {
        let body = serde_json::json!({
            "name": mode,
            "isolation": mode,
            "provider": "codex",
            "network": "trusted",
            "sandbox": {"network": true, "isolation": "unchanged"}
        });
        client.execute(
            "INSERT INTO agent_definitions(id, name, source, definition_json) \
             VALUES ($1, $2, 'custom', $3::text::jsonb)",
            &[&Uuid::new_v4(), &mode, &body.to_string()],
        )?;
    }
    let report = SchemaRunner::with_migrations_for_test(
        &mut client,
        "public",
        &MIGRATIONS[..=migration_index],
    )?
    .apply()?;
    assert_eq!(report.migrations_applied, 1);
    for table in ["tasks", "build_profiles"] {
        let modes: Vec<String> = client
            .query(
                &format!("SELECT checkout_mode FROM {table} ORDER BY checkout_mode"),
                &[],
            )?
            .iter()
            .map(|row| row.get(0))
            .collect();
        assert_eq!(modes, ["clone", "none", "worktree"]);
    }
    for row in client.query(
        "SELECT name, definition_json::text FROM agent_definitions",
        &[],
    )? {
        let name: String = row.get(0);
        let body: serde_json::Value = serde_json::from_str(row.get::<_, &str>(1))?;
        assert_eq!(body["checkout_mode"], name);
        assert!(body.get("isolation").is_none());
        assert_eq!(body["provider"], "codex");
        assert_eq!(body["network"], "trusted");
        assert_eq!(body["sandbox"]["network"], true);
        assert_eq!(body["sandbox"]["isolation"], "unchanged");
    }
    let invalid_mode = client
        .execute("UPDATE tasks SET checkout_mode = 'current'", &[])
        .expect_err("retired checkout modes must fail the renamed constraint");
    assert_eq!(invalid_mode.code(), Some(&SqlState::CHECK_VIOLATION));
    assert_eq!(
        SchemaRunner::with_migrations_for_test(
            &mut client,
            "public",
            &MIGRATIONS[..=migration_index],
        )?
        .apply()?
        .migrations_applied,
        0
    );
    Ok(())
}

#[test]
fn task_config_alias_upgrade_preserves_overrides_and_stamps_receipt() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    install_baseline(&mut client)?;
    // Reconstruct the pre-434 state using the real schema and migration runner.
    client.batch_execute(
        "DELETE FROM schema_migrations WHERE version = 434; \
         UPDATE config_state SET revision = 7 WHERE id; \
         INSERT INTO config_store(key, value, source, revision) \
         VALUES ('gobby_tasks.validation.max_iterations', '7', 'user', 7);",
    )?;

    SchemaRunner::new(&mut client, "public")?.apply()?;
    let row = client.query_one(
        "SELECT key, value, source, revision FROM config_store \
         WHERE key IN ('gobby_tasks.validation.max_iterations', \
                       'gobby-tasks.validation.max_iterations')",
        &[],
    )?;
    assert_eq!(
        row.get::<_, String>(0),
        "gobby-tasks.validation.max_iterations"
    );
    assert_eq!(row.get::<_, String>(1), "7");
    assert_eq!(row.get::<_, String>(2), "user");
    assert_eq!(row.get::<_, i64>(3), 8);
    let migration = MIGRATIONS
        .iter()
        .find(|candidate| candidate.version == 434)
        .expect("migration 434 must stay registered");
    assert_eq!(migration_receipt_count(&mut client, migration)?, 1);

    SchemaRunner::new(&mut client, "public")?.apply()?;
    let revision: i64 = client
        .query_one("SELECT revision FROM config_state WHERE id", &[])?
        .get(0);
    assert_eq!(revision, 8);
    Ok(())
}

#[test]
fn workspaces_migration_scopes_refs_and_pane_terminals() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    install_baseline(&mut client)?;
    for table in ["workspaces", "workspace_tabs", "workspace_panes"] {
        let created: Option<String> = client
            .query_one("SELECT to_regclass($1::text)::text", &[&table])?
            .get(0);
        assert_eq!(
            created.as_deref(),
            Some(table),
            "migration 440 creates {table}"
        );
        assert_runtime_crud_privileges(&mut client, table)?;
    }

    client.batch_execute(
        "
        INSERT INTO users (id, email, name, password_hash)
        VALUES ('99999999-9999-4999-8999-999999999999', 'workspaces@test.local', 'ws', 'x');
        INSERT INTO machines (id, hostname, owner_user_id) VALUES
            ('aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa', 'node-a', '99999999-9999-4999-8999-999999999999'),
            ('22222222-2222-4222-8222-222222222222', 'node-b', '99999999-9999-4999-8999-999999999999');
        INSERT INTO projects (id, name) VALUES
            ('bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb', 'tab-project'),
            ('cccccccc-cccc-4ccc-8ccc-cccccccccccc', 'focus-project');
        INSERT INTO worktrees (id, project_id, machine_id, worktree_path)
        VALUES ('dddddddd-dddd-4ddd-8ddd-dddddddddddd', 'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb',
                'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa', '/tmp/workspace-tab');
        INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, project_id)
        VALUES ('eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee', 'native', 'gobby', 'pending', 'pane-1',
                'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa', 'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb');
        UPDATE machines SET ref = 1 WHERE id = 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa';
        INSERT INTO workspaces (id, machine_id, ref, name, focused_project_id) VALUES
            ('ffffffff-ffff-4fff-8fff-ffffffffffff', 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa', 1,
             'main', 'cccccccc-cccc-4ccc-8ccc-cccccccccccc'),
            ('66666666-6666-4666-8666-666666666666', '22222222-2222-4222-8222-222222222222', 1,
             'main', NULL);
        INSERT INTO workspace_tabs (id, workspace_id, ref, project_id, worktree_id, position, layout)
        VALUES
            ('11111111-1111-4111-8111-111111111111', 'ffffffff-ffff-4fff-8fff-ffffffffffff', 1,
             'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb', 'dddddddd-dddd-4ddd-8ddd-dddddddddddd', 0,
             '{\"kind\":\"pane\",\"pane_id\":\"33333333-3333-4333-8333-333333333333\"}'),
            ('77777777-7777-4777-8777-777777777777', '66666666-6666-4666-8666-666666666666', 1,
             'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb', NULL, 0,
             '{\"kind\":\"pane\",\"pane_id\":\"88888888-8888-4888-8888-888888888888\"}');
        INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal) VALUES
            ('33333333-3333-4333-8333-333333333333', '11111111-1111-4111-8111-111111111111', 1,
             'eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee', true),
            ('44444444-4444-4444-8444-444444444444', '11111111-1111-4111-8111-111111111111', 2,
             NULL, false),
            ('55555555-5555-4555-8555-555555555555', '11111111-1111-4111-8111-111111111111', 3,
             NULL, false),
            ('88888888-8888-4888-8888-888888888888', '77777777-7777-4777-8777-777777777777', 1,
             NULL, true);
        ",
    )?;

    // Refs are unique per scope: node per owner, workspace per node, tab and pane per parent.
    for (duplicate, expected) in [
        (
            "UPDATE machines SET ref = 1 WHERE id = '22222222-2222-4222-8222-222222222222'",
            SqlState::UNIQUE_VIOLATION,
        ),
        (
            "INSERT INTO workspaces (id, machine_id, ref, name) VALUES (gen_random_uuid(), \
             'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa', 1, 'other')",
            SqlState::UNIQUE_VIOLATION,
        ),
        (
            "INSERT INTO workspaces (id, machine_id, ref, name) VALUES (gen_random_uuid(), \
             'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa', 2, 'main')",
            SqlState::UNIQUE_VIOLATION,
        ),
        (
            "INSERT INTO workspace_tabs (id, workspace_id, ref, project_id, position, layout) \
             VALUES (gen_random_uuid(), 'ffffffff-ffff-4fff-8fff-ffffffffffff', 1, \
             'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb', 1, '{}')",
            SqlState::UNIQUE_VIOLATION,
        ),
        (
            "INSERT INTO workspace_tabs (id, workspace_id, ref, project_id, position, layout) \
             VALUES (gen_random_uuid(), 'ffffffff-ffff-4fff-8fff-ffffffffffff', 2, NULL, 1, '{}')",
            SqlState::NOT_NULL_VIOLATION,
        ),
        (
            "INSERT INTO workspace_panes (id, tab_id, ref, owns_terminal) VALUES \
             (gen_random_uuid(), '11111111-1111-4111-8111-111111111111', 1, false)",
            SqlState::UNIQUE_VIOLATION,
        ),
        // One terminal sits in at most one pane, so a racing adopt loses.
        (
            "INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal) VALUES \
             (gen_random_uuid(), '11111111-1111-4111-8111-111111111111', 4, \
             'eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee', false)",
            SqlState::UNIQUE_VIOLATION,
        ),
    ] {
        let error = client.batch_execute(duplicate).expect_err(duplicate);
        assert_eq!(error.code(), Some(&expected), "{duplicate}");
    }

    let pane_label = "UPDATE workspace_panes SET label = $1 \
                      WHERE id = '33333333-3333-4333-8333-333333333333'";
    client.execute(pane_label, &[&"é".repeat(512)])?;
    let error = client
        .execute(pane_label, &[&"é".repeat(513)])
        .expect_err("a label over 1024 bytes must fail the byte limit");
    assert_eq!(error.code(), Some(&SqlState::CHECK_VIOLATION));

    // Removing a referenced worktree, terminal, or focus project clears the reference.
    client.batch_execute(
        "DELETE FROM worktrees WHERE id = 'dddddddd-dddd-4ddd-8ddd-dddddddddddd';
         DELETE FROM terminals WHERE id = 'eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee';
         DELETE FROM projects WHERE id = 'cccccccc-cccc-4ccc-8ccc-cccccccccccc';",
    )?;
    let cleared = client.query_one(
        "SELECT \
             (SELECT worktree_id IS NULL FROM workspace_tabs \
              WHERE id = '11111111-1111-4111-8111-111111111111'), \
             (SELECT terminal_id IS NULL FROM workspace_panes \
              WHERE id = '33333333-3333-4333-8333-333333333333'), \
             (SELECT focused_project_id IS NULL FROM workspaces \
              WHERE id = 'ffffffff-ffff-4fff-8fff-ffffffffffff')",
        &[],
    )?;
    assert!(cleared.get::<_, bool>(0), "worktree delete clears the tab");
    assert!(cleared.get::<_, bool>(1), "terminal delete clears the pane");
    assert!(
        cleared.get::<_, bool>(2),
        "project delete clears the focus hint"
    );

    // A workspace delete cascades through its tabs and panes; a project delete removes its tabs.
    client.batch_execute(
        "DELETE FROM workspaces WHERE id = '66666666-6666-4666-8666-666666666666';
         DELETE FROM projects WHERE id = 'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb';",
    )?;
    let remaining = client.query_one(
        "SELECT (SELECT count(*) FROM workspaces), (SELECT count(*) FROM workspace_tabs), \
                (SELECT count(*) FROM workspace_panes)",
        &[],
    )?;
    assert_eq!(
        (
            remaining.get::<_, i64>(0),
            remaining.get::<_, i64>(1),
            remaining.get::<_, i64>(2)
        ),
        (1, 0, 0)
    );
    Ok(())
}

#[test]
fn docker_pgaudit_probe_database_is_still_a_fresh_lineage() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    // Exactly what the Docker image's initdb pgAudit bootstrap leaves behind.
    client.batch_execute(
        "CREATE TABLE _pgaudit_probe (id integer PRIMARY KEY, last_probed_at timestamptz);\
         INSERT INTO _pgaudit_probe (id, last_probed_at) VALUES (1, NOW())",
    )?;

    let report = SchemaRunner::new(&mut client, "public")?.apply()?;

    assert!(
        report.baseline_applied,
        "a database holding only pre-baseline infra must baseline, not refuse as corrupt"
    );
    let probe_rows: i64 = client
        .query_one("SELECT count(*) FROM _pgaudit_probe", &[])?
        .get(0);
    assert_eq!(probe_rows, 1, "baselining must not disturb the probe row");
    Ok(())
}

#[test]
fn unrecognized_receipt_still_rejects() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    install_baseline(&mut client)?;
    client.execute(
        "UPDATE schema_migrations SET checksum = 'unrecognized' WHERE version = $1",
        &[&BASELINE_VERSION],
    )?;

    let error = SchemaRunner::new(&mut client, "public")?
        .apply()
        .expect_err("arbitrary receipt checksums must remain corrupt");
    assert!(
        error
            .to_string()
            .contains("recreate from a verified backup")
    );

    client.execute(
        "UPDATE schema_migrations SET filename = 'unexpected@420', checksum = $1 WHERE version = $2",
        &[&BASELINE_CHECKSUM, &BASELINE_VERSION],
    )?;
    let error = SchemaRunner::new(&mut client, "public")?
        .apply()
        .expect_err("arbitrary receipt filenames must remain corrupt");
    assert!(
        error
            .to_string()
            .contains("recreate from a verified backup")
    );
    Ok(())
}

#[test]
fn prior_canonical_baseline_receipt_is_accepted() -> anyhow::Result<()> {
    assert_eq!(BASELINE_VERSION, PRIOR_BASELINE_VERSION + 1);
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    install_baseline(&mut client)?;
    client.execute(
        "UPDATE schema_migrations SET version = $1, filename = $2, checksum = $3 \
         WHERE version = $4",
        &[
            &PRIOR_BASELINE_VERSION,
            &format!("baseline@{PRIOR_BASELINE_VERSION}"),
            &PRIOR_BASELINE_CHECKSUM,
            &BASELINE_VERSION,
        ],
    )?;

    let report = SchemaRunner::new(&mut client, "public")?.apply()?;
    assert!(!report.baseline_applied);
    assert_eq!(report.migrations_applied, 0);
    SchemaRunner::new(&mut client, "public")?.verify()?;
    Ok(())
}

#[test]
fn prior_420_receipt_upgrades_retention_schema_and_matches_fresh() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    install_baseline(&mut client)?;
    // Reconstruct the exact pre-465 catalog and its released baseline receipt. The 493 receipt
    // goes too, since 493 alters the table that 465 creates.
    client.batch_execute(
        "DROP INDEX idx_token_events_event_at; DROP TABLE token_event_retention_totals; \
         DELETE FROM schema_migrations WHERE version IN (465, 493);",
    )?;
    client.execute(
        "UPDATE schema_migrations SET checksum=$1 WHERE version=420",
        &[&"f8e4cea2f63769a2fd2b32a93a56574c4fda3d335a745aa0970cfea6a2596b55"],
    )?;
    let report = SchemaRunner::new(&mut client, "public")?.apply()?;
    assert!(!report.baseline_applied);
    assert_eq!(report.migrations_applied, 2);
    SchemaRunner::new(&mut client, "public")?.verify()?;
    let upgraded = super::catalog_manifest(&mut client, "public")?;
    let Some((_fresh_database, mut fresh)) = scratch_database()? else {
        anyhow::bail!("test database disappeared during schema comparison");
    };
    install_baseline(&mut fresh)?;
    assert_eq!(upgraded, super::catalog_manifest(&mut fresh, "public")?);
    Ok(())
}

#[test]
fn lock_and_recovery_tests_repair_an_invalid_concurrent_index() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::with_migrations_for_test(&mut client, "public", &[])?.apply()?;
    client.batch_execute(
        "CREATE TABLE recovery_values(id integer); INSERT INTO recovery_values VALUES (1), (1)",
    )?;
    let first_error =
        SchemaRunner::with_migrations_for_test(&mut client, "public", RECOVERY_MIGRATIONS)?
            .apply()
            .expect_err("duplicate values must interrupt concurrent unique-index creation");
    assert!(matches!(first_error, SchemaError::Postgres(_)));
    let invalid: bool = client
        .query_one(
            "SELECT NOT indisvalid FROM pg_index WHERE indexrelid = 'schema_recovery_idx'::regclass",
            &[],
        )?
        .get(0);
    assert!(invalid);

    client.execute(
        "DELETE FROM recovery_values WHERE ctid IN (SELECT ctid FROM recovery_values LIMIT 1)",
        &[],
    )?;
    let report =
        SchemaRunner::with_migrations_for_test(&mut client, "public", RECOVERY_MIGRATIONS)?
            .apply()?;
    assert_eq!(report.migrations_applied, 1);
    let valid: bool = client
        .query_one(
            "SELECT indisvalid FROM pg_index WHERE indexrelid = 'schema_recovery_idx'::regclass",
            &[],
        )?
        .get(0);
    assert!(valid);
    Ok(())
}

#[test]
fn lock_and_recovery_tests_database_apply_lock_serializes_schemas() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((database, mut lock_client)) = scratch_database()? else {
        return Ok(());
    };
    let mut apply_client = database.connect()?;
    for schema in ["schema_lock_a", "schema_lock_b"] {
        SchemaRunner::new(&mut lock_client, schema)?.apply()?;
    }
    lock_client.batch_execute("SET search_path TO schema_lock_a, pg_catalog")?;
    lock_client.query_one(
        "SELECT pg_advisory_lock(hashtext('postgres_migrations_apply'), 0)",
        &[],
    )?;

    let (sender, receiver) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let result = SchemaRunner::new(&mut apply_client, "schema_lock_b")
            .and_then(|mut runner| runner.apply())
            .map_err(|error| error.to_string());
        sender.send(result).expect("receiver remains available");
    });
    // The baseline creates cluster-global roles and the shared gobby_agent_auth
    // objects, so applying another schema must wait for the database-wide lock.
    assert!(
        matches!(
            receiver.recv_timeout(StdDuration::from_secs(2)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ),
        "apply for another schema must block while the database apply lock is held"
    );
    lock_client.query_one(
        "SELECT pg_advisory_unlock(hashtext('postgres_migrations_apply'), 0)",
        &[],
    )?;
    let result = receiver
        .recv_timeout(StdDuration::from_secs(30))
        .expect("apply must proceed once the database apply lock is released");
    worker.join().expect("schema worker must not panic");
    result.map_err(anyhow::Error::msg)?;
    Ok(())
}

fn wait_for_schema_lock(client: &mut Client, pid: i32) -> anyhow::Result<(String, String)> {
    let deadline = std::time::Instant::now() + StdDuration::from_secs(5);
    loop {
        let row = client.query_one(
            "SELECT wait_event_type, wait_event, query FROM pg_stat_activity WHERE pid = $1",
            &[&pid],
        )?;
        if row.get::<_, Option<String>>(0).as_deref() == Some("Lock") {
            return Ok((row.get(1), row.get(2)));
        }
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "schema worker did not reach its catalog lock"
        );
        std::thread::sleep(StdDuration::from_millis(10));
    }
}

#[test]
fn baseline_catalog_lock_serializes_role_bootstrap_across_databases() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((first_database, mut first)) = scratch_database()? else {
        return Ok(());
    };
    let Some((_second_database, mut second)) = scratch_database()? else {
        return Ok(());
    };
    install_baseline(&mut first)?;
    let mut observer = first_database.connect()?;
    second.batch_execute("SET statement_timeout = '15s'; SET lock_timeout = '45s'")?;
    let pid: i32 = second.query_one("SELECT pg_backend_pid()", &[])?.get(0);
    let mut held = first.transaction()?;
    // Even an unchanged ALTER writes the shared pg_authid tuple. The old
    // per-database advisory locks let the second baseline read that stale row.
    held.batch_execute("ALTER ROLE gobby_agent_issuer NOLOGIN")?;
    let (wait, outcome) = std::thread::scope(|scope| -> anyhow::Result<_> {
        let worker = scope.spawn(move || {
            SchemaRunner::new(&mut second, "cross_database_baseline")
                .and_then(|mut runner| runner.apply())
                .map_err(|error| format!("{error:?}"))?;
            let timeout: String = second
                .query_one("SHOW lock_timeout", &[])
                .map_err(|error| error.to_string())?
                .get(0);
            Ok::<_, String>(timeout)
        });
        let wait = wait_for_schema_lock(&mut observer, pid);
        held.commit()?;
        let outcome = worker.join().expect("schema worker must not panic");
        Ok((wait?, outcome))
    })?;
    assert_eq!(outcome.map_err(anyhow::Error::msg)?, "45s");
    assert_eq!(wait.0, "relation");
    assert!(wait.1.contains("LOCK TABLE pg_catalog.pg_authid"));
    Ok(())
}

#[test]
fn baseline_catalog_lock_respects_shorter_timeout_and_recovers() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_first_database, mut first)) = scratch_database()? else {
        return Ok(());
    };
    let Some((_second_database, mut second)) = scratch_database()? else {
        return Ok(());
    };
    second.batch_execute("SET statement_timeout = '5s'; SET lock_timeout = '100ms'")?;
    let mut held = first.transaction()?;
    held.batch_execute("LOCK TABLE pg_catalog.pg_authid IN SHARE ROW EXCLUSIVE MODE")?;
    let started = std::time::Instant::now();
    let outcome = SchemaRunner::new(&mut second, "timed_out_baseline")?.apply();
    held.rollback()?;
    let error = outcome.expect_err("the caller's shorter catalog lock timeout must be retained");
    assert!(
        matches!(error, SchemaError::Postgres(ref error) if error.code() == Some(&SqlState::LOCK_NOT_AVAILABLE))
    );
    assert!(started.elapsed() < StdDuration::from_secs(2));
    let timeout: String = second.query_one("SHOW lock_timeout", &[])?.get(0);
    assert_eq!(timeout, "100ms");
    let report = SchemaRunner::new(&mut second, "timed_out_baseline")?.apply()?;
    assert!(report.baseline_applied);
    let timeout: String = second.query_one("SHOW lock_timeout", &[])?.get(0);
    assert_eq!(timeout, "100ms");
    Ok(())
}

/// Hold the catalog lock on `client` until `release` fires or `hold` passes,
/// signalling `locked` once it is held.
fn hold_catalog_lock(
    client: &mut Client,
    locked: mpsc::Sender<()>,
    release: &mpsc::Receiver<()>,
    hold: StdDuration,
) -> Result<(), postgres::Error> {
    let mut held = client.transaction()?;
    held.batch_execute("LOCK TABLE pg_catalog.pg_authid IN SHARE ROW EXCLUSIVE MODE")?;
    let _ = locked.send(());
    let _ = release.recv_timeout(hold);
    held.rollback()
}

#[test]
fn baseline_catalog_lock_wait_stops_at_its_deadline() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_first_database, mut first)) = scratch_database()? else {
        return Ok(());
    };
    let Some((_second_database, mut second)) = scratch_database()? else {
        return Ok(());
    };
    second.batch_execute("SET statement_timeout = '30s'; SET lock_timeout = '20s'")?;
    let (locked, on_locked) = mpsc::channel();
    let (release, on_release) = mpsc::channel();
    let outcome = std::thread::scope(|scope| -> anyhow::Result<_> {
        // A wait that ignores its deadline gets the lock when this hold ends.
        let holder = scope.spawn(move || {
            hold_catalog_lock(&mut first, locked, &on_release, StdDuration::from_secs(5))
        });
        on_locked.recv_timeout(StdDuration::from_secs(30))?;
        let outcome = SchemaRunner::new(&mut second, "deadline_baseline")?
            .with_catalog_lock_wait(StdDuration::from_millis(100), StdDuration::from_millis(300))
            .apply();
        let _ = release.send(());
        holder.join().expect("lock holder must not panic")?;
        Ok(outcome)
    })?;
    let error = outcome.expect_err("the wait must stop at its deadline while the lock is held");
    assert!(
        matches!(error, SchemaError::Postgres(ref error) if error.code() == Some(&SqlState::LOCK_NOT_AVAILABLE))
    );
    let timeout: String = second.query_one("SHOW lock_timeout", &[])?.get(0);
    assert_eq!(timeout, "20s");
    Ok(())
}

#[test]
fn baseline_catalog_lock_wait_outlasts_one_attempt() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_first_database, mut first)) = scratch_database()? else {
        return Ok(());
    };
    let Some((_second_database, mut second)) = scratch_database()? else {
        return Ok(());
    };
    second.batch_execute("SET statement_timeout = '30s'; SET lock_timeout = '20s'")?;
    let (locked, on_locked) = mpsc::channel();
    let (_release, on_release) = mpsc::channel();
    let report = std::thread::scope(|scope| -> anyhow::Result<_> {
        // Held across several 100 ms attempts, then released.
        let holder = scope.spawn(move || {
            hold_catalog_lock(
                &mut first,
                locked,
                &on_release,
                StdDuration::from_millis(600),
            )
        });
        on_locked.recv_timeout(StdDuration::from_secs(30))?;
        let report = SchemaRunner::new(&mut second, "retried_baseline")?
            .with_catalog_lock_wait(StdDuration::from_millis(100), StdDuration::from_secs(20))
            .apply()?;
        holder.join().expect("lock holder must not panic")?;
        Ok(report)
    })?;
    assert!(report.baseline_applied);
    let timeout: String = second.query_one("SHOW lock_timeout", &[])?.get(0);
    assert_eq!(timeout, "20s");
    Ok(())
}

#[test]
fn baseline_catalog_lock_retry_follows_no_attempt_that_covered_the_budget() {
    let ms = StdDuration::from_millis;
    // The production default: one 30 s attempt, even when it ended with
    // milliseconds of the budget left.
    assert_eq!(
        catalog_lock_retry(ms(30_000), ms(30_000), ms(30_000) - ms(2)),
        None
    );
    // A caller's shorter lock_timeout is the whole budget of one attempt.
    assert_eq!(
        catalog_lock_retry(ms(30_000), ms(100), ms(100) - ms(2)),
        None
    );
}

#[test]
fn baseline_catalog_lock_retry_starts_nothing_without_a_millisecond_left() {
    let ms = StdDuration::from_millis;
    let us = StdDuration::from_micros;
    assert_eq!(
        catalog_lock_retry(ms(100), ms(300), ms(300) - us(400)),
        None
    );
    assert_eq!(catalog_lock_retry(ms(100), ms(300), ms(300)), None);
    assert_eq!(catalog_lock_retry(ms(100), ms(300), ms(250)), Some(ms(50)));
    assert_eq!(catalog_lock_retry(ms(100), ms(300), ms(100)), Some(ms(100)));
}

#[test]
fn baseline_catalog_lock_releases_after_baseline_failure() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_first_database, mut first)) = scratch_database()? else {
        return Ok(());
    };
    let Some((_second_database, mut second)) = scratch_database()? else {
        return Ok(());
    };
    first.batch_execute(
        "CREATE FUNCTION public.fail_baseline_table() RETURNS event_trigger LANGUAGE plpgsql AS $$ \
         BEGIN RAISE EXCEPTION 'baseline rollback probe'; END $$; \
         CREATE EVENT TRIGGER fail_baseline_table ON ddl_command_start \
         WHEN TAG IN ('CREATE TABLE') EXECUTE FUNCTION public.fail_baseline_table()",
    )?;
    let error = SchemaRunner::new(&mut first, "failed_baseline")?
        .apply()
        .expect_err("the controlled table DDL failure must abort the baseline");
    assert!(
        matches!(error, SchemaError::Postgres(ref error) if error.code() == Some(&SqlState::RAISE_EXCEPTION))
    );
    let mut probe = second.transaction()?;
    probe.batch_execute("LOCK TABLE pg_catalog.pg_authid IN SHARE ROW EXCLUSIVE MODE NOWAIT")?;
    probe.rollback()?;
    first.batch_execute(
        "DROP EVENT TRIGGER fail_baseline_table; DROP FUNCTION public.fail_baseline_table()",
    )?;
    assert!(
        SchemaRunner::new(&mut first, "failed_baseline")?
            .apply()?
            .baseline_applied
    );
    Ok(())
}

#[test]
fn lock_and_recovery_tests_failed_apply_releases_database_apply_lock() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    install_baseline(&mut client)?;
    client.execute(
        "UPDATE schema_migrations SET checksum = 'unrecognized' WHERE version = $1",
        &[&BASELINE_VERSION],
    )?;

    let error = SchemaRunner::new(&mut client, "public")?
        .apply()
        .expect_err("a corrupt receipt must fail inside the locked apply section");
    assert!(
        error
            .to_string()
            .contains("recreate from a verified backup"),
        "failure must come from apply_locked, got: {error}"
    );

    // The session-level lock lives on the runner's connection, so a fresh
    // connection can only take it if the failed apply released it.
    let mut probe = database.connect()?;
    let acquired: bool = probe
        .query_one(
            "SELECT pg_try_advisory_lock(hashtext('postgres_migrations_apply'), 0)",
            &[],
        )?
        .get(0);
    assert!(
        acquired,
        "a failed apply must release the database apply lock"
    );
    probe.query_one(
        "SELECT pg_advisory_unlock(hashtext('postgres_migrations_apply'), 0)",
        &[],
    )?;
    Ok(())
}

#[test]
fn migrations_directory_exists_and_registry_is_contiguous_above_baseline() {
    let migrations_dir =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/schema/migrations");
    assert!(
        migrations_dir.is_dir(),
        "crates/gcore/assets/schema/migrations must exist for versions after baseline@420"
    );
    for (offset, migration) in MIGRATIONS.iter().enumerate() {
        let expected_version = BASELINE_VERSION + 1 + i32::try_from(offset).expect("offset fits");
        assert_eq!(
            migration.version, expected_version,
            "registered migrations must be contiguous from baseline {BASELINE_VERSION} + 1"
        );
        assert_eq!(
            super::assets::sha256_hex(migration.sql.as_bytes()),
            migration.checksum,
            "checksum must match the embedded SQL for {}",
            migration.filename
        );
    }
    assert!(
        DESTRUCTIVE_MIGRATION.version > BASELINE_VERSION
            && GUARDED_MIGRATION.version > BASELINE_VERSION,
        "injected probe versions must sit above baseline {BASELINE_VERSION}"
    );
    assert_eq!(
        super::assets::sha256_hex(DESTRUCTIVE_MIGRATION.sql.as_bytes()),
        DESTRUCTIVE_MIGRATION.checksum
    );
    assert_eq!(
        super::assets::sha256_hex(GUARDED_MIGRATION.sql.as_bytes()),
        GUARDED_MIGRATION.checksum
    );
}

#[test]
fn directive_marked_migration_executes_on_fresh_lineage() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };

    let report =
        SchemaRunner::with_migrations_for_test(&mut client, "public", DESTRUCTIVE_MIGRATIONS)?
            .apply()?;
    assert!(report.baseline_applied);
    assert_eq!(report.migrations_applied, 1);

    let table_exists: bool = client
        .query_one("SELECT to_regclass('gate_probe') IS NOT NULL", &[])?
        .get(0);
    assert!(
        table_exists,
        "the retired directive is an inert comment; its body must execute"
    );
    let receipt_count: i64 = client
        .query_one(
            "SELECT COUNT(*) FROM schema_migrations WHERE version = 421 AND filename = $1 AND checksum = $2",
            &[&DESTRUCTIVE_MIGRATION.filename, &DESTRUCTIVE_MIGRATION.checksum],
        )?
        .get(0);
    assert_eq!(receipt_count, 1);

    let second =
        SchemaRunner::with_migrations_for_test(&mut client, "public", DESTRUCTIVE_MIGRATIONS)?
            .apply()?;
    assert!(!second.baseline_applied);
    assert_eq!(second.migrations_applied, 0);
    Ok(())
}

#[test]
fn directive_marked_migration_executes_on_existing_lineage() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::with_migrations_for_test(&mut client, "public", &[])?.apply()?;

    let report =
        SchemaRunner::with_migrations_for_test(&mut client, "public", DESTRUCTIVE_MIGRATIONS)?
            .apply()?;
    assert_eq!(report.migrations_applied, 1);
    let table_exists: bool = client
        .query_one("SELECT to_regclass('gate_probe') IS NOT NULL", &[])?
        .get(0);
    assert!(table_exists);
    assert_eq!(
        migration_receipt_count(&mut client, &DESTRUCTIVE_MIGRATION)?,
        1
    );
    Ok(())
}

#[test]
fn directive_marked_migration_applies_in_pending_batch_order() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::with_migrations_for_test(&mut client, "public", &[])?.apply()?;

    assert_eq!(
        super::assets::sha256_hex(COPY_THEN_FENCE.sql.as_bytes()),
        COPY_THEN_FENCE.checksum
    );
    assert_eq!(
        super::assets::sha256_hex(DESTRUCTIVE_AFTER_COPY.sql.as_bytes()),
        DESTRUCTIVE_AFTER_COPY.checksum
    );

    let report =
        SchemaRunner::with_migrations_for_test(&mut client, "public", COPY_THEN_DESTRUCTIVE)?
            .apply()?;
    assert_eq!(report.migrations_applied, 2);

    let copy_exists: bool = client
        .query_one("SELECT to_regclass('copy_probe') IS NOT NULL", &[])?
        .get(0);
    let drop_exists: bool = client
        .query_one("SELECT to_regclass('drop_probe') IS NOT NULL", &[])?
        .get(0);
    assert!(copy_exists);
    assert!(drop_exists);
    assert_eq!(migration_receipt_count(&mut client, &COPY_THEN_FENCE)?, 1);
    assert_eq!(
        migration_receipt_count(&mut client, &DESTRUCTIVE_AFTER_COPY)?,
        1
    );
    Ok(())
}

#[test]
fn guarded_nondestructive_migration_applies_on_fresh() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };

    let fresh = SchemaRunner::with_migrations_for_test(&mut client, "public", GUARDED_MIGRATIONS)?
        .apply()?;
    assert!(fresh.baseline_applied);
    assert_eq!(fresh.migrations_applied, 1);
    let copied: bool = client
        .query_one(
            "SELECT to_regclass('guarded_probe_copied') IS NOT NULL",
            &[],
        )?
        .get(0);
    assert!(!copied, "absent source must keep the guarded body a no-op");
    assert_eq!(migration_receipt_count(&mut client, &GUARDED_MIGRATION)?, 1);

    let fresh_replay =
        SchemaRunner::with_migrations_for_test(&mut client, "public", GUARDED_MIGRATIONS)?
            .apply()?;
    assert!(!fresh_replay.baseline_applied);
    assert_eq!(fresh_replay.migrations_applied, 0);
    Ok(())
}

#[test]
fn code_inheritance_has_gcode_project_policies() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::new(&mut client, "public")?.apply()?;
    assert_gcode_rls_policies(&mut client)?;

    let owner_user_id = Uuid::new_v4();
    let machine_id = Uuid::new_v4();
    let project_id = Uuid::new_v4();
    let other_project_id = Uuid::new_v4();
    let parent_session_id = Uuid::new_v4();
    let child_session_id = Uuid::new_v4();
    let agent_run_id = Uuid::new_v4();
    let worktree_id = Uuid::new_v4();
    let execution_id = Uuid::new_v4();
    let password = format!("gobby-inheritance-rls-{}", Uuid::new_v4().simple());

    client.execute(
        "INSERT INTO users(id, email, name, password_hash) \
         VALUES ($1, 'inheritance-rls@example.invalid', 'Inheritance RLS', 'test-only')",
        &[&owner_user_id],
    )?;
    client.execute(
        "INSERT INTO machines(id, hostname, owner_user_id) VALUES ($1, 'inheritance-rls', $2)",
        &[&machine_id, &owner_user_id],
    )?;
    client.execute(
        "INSERT INTO projects(id, name) VALUES ($1, 'parent'), ($2, 'other')",
        &[&project_id, &other_project_id],
    )?;
    client.execute(
        "INSERT INTO project_checkouts(machine_id, project_id, root_path) \
         VALUES ($1, $2, '/tmp/gobby-inheritance'), ($1, $3, '/tmp/other')",
        &[&machine_id, &project_id, &other_project_id],
    )?;
    client.execute(
        "INSERT INTO sessions(id, external_id, machine_id, source, project_id) \
         VALUES ($1, 'inheritance-parent', $2, 'test', $3)",
        &[&parent_session_id, &machine_id, &project_id],
    )?;
    client.execute(
        "INSERT INTO worktrees(id, project_id, machine_id, branch_name, worktree_path) \
         VALUES ($1, $2, $3, 'inheritance-rls', '/tmp/gobby-inheritance')",
        &[&worktree_id, &project_id, &machine_id],
    )?;
    client.execute(
        "INSERT INTO agent_runs(id, machine_id, parent_session_id, provider, prompt, worktree_id) \
         VALUES ($1, $2, $3, 'test', 'inheritance rls', $4)",
        &[&agent_run_id, &machine_id, &parent_session_id, &worktree_id],
    )?;
    client.execute(
        "INSERT INTO sessions( \
             id, external_id, machine_id, source, project_id, parent_session_id, agent_run_id \
         ) VALUES ($1, 'inheritance-child', $2, 'test', $3, $4, $5)",
        &[
            &child_session_id,
            &machine_id,
            &project_id,
            &parent_session_id,
            &agent_run_id,
        ],
    )?;
    client.execute(
        "INSERT INTO code_indexed_projects(id) VALUES ($1), ($2)",
        &[&project_id, &other_project_id],
    )?;
    client.execute(
        "INSERT INTO code_indexed_files(id, project_id, file_path, language, content_hash) \
         VALUES ($1, $2, 'a.rs', 'rust', 'hash-a'), ($3, $4, 'b.rs', 'rust', 'hash-b')",
        &[
            &Uuid::new_v4(),
            &project_id,
            &Uuid::new_v4(),
            &other_project_id,
        ],
    )?;

    let role_name: String = client
        .query_one(
            "SELECT role_name::TEXT FROM gobby_agent_auth.issue_principal( \
                 $1, 'agent_run', $2, $3, $4, \
                 clock_timestamp() + INTERVAL '10 minutes', $5 \
             )",
            &[
                &execution_id,
                &child_session_id,
                &agent_run_id,
                &machine_id,
                &password,
            ],
        )?
        .get(0);
    let bound_overlay_id: Option<Uuid> = client
        .query_one(
            "SELECT code_overlay_project_id FROM gobby_agent_auth.principal_bindings \
             WHERE managed_execution_id = $1",
            &[&execution_id],
        )?
        .get(0);
    let write_project_id = bound_overlay_id.unwrap_or(project_id);
    if bound_overlay_id.is_some() {
        client.execute(
            "INSERT INTO code_indexed_projects(id) VALUES ($1)",
            &[&write_project_id],
        )?;
        client.execute(
            "INSERT INTO code_indexed_files(id, project_id, file_path, language, content_hash) \
             VALUES ($1, $2, 'a.rs', 'rust', 'hash-a')",
            &[&Uuid::new_v4(), &write_project_id],
        )?;
    }

    let validation = match database.connect_as(&role_name, &password) {
        Ok(mut scoped) => (|| -> anyhow::Result<()> {
            scoped.execute(
                "INSERT INTO code_inheritance(\
                     project_id, source_name, target_name, heritage_kind, file_path, content_hash, line\
                 ) VALUES ($1, 'Derived', 'Base', 'EXTENDS', 'a.rs', 'hash-a', 1)",
                &[&write_project_id],
            )?;
            let visible: i64 = scoped
                .query_one("SELECT count(*) FROM code_inheritance", &[])?
                .get(0);
            assert_eq!(visible, 1, "same-project inheritance rows must be readable");
            let error = scoped
                .execute(
                    "INSERT INTO code_inheritance(\
                         project_id, source_name, target_name, heritage_kind, file_path, content_hash, line\
                     ) VALUES ($1, 'Other', 'Base', 'EXTENDS', 'b.rs', 'hash-b', 1)",
                    &[&other_project_id],
                )
                .expect_err("cross-project inheritance inserts must fail RLS");
            assert_eq!(error.code(), Some(&SqlState::INSUFFICIENT_PRIVILEGE));
            Ok(())
        })(),
        Err(error) => Err(error.into()),
    };
    let revoke_result = client.query_one(
        "SELECT gobby_agent_auth.revoke_principal($1, 1)",
        &[&execution_id],
    );
    validation?;
    revoke_result?;
    Ok(())
}

#[test]
fn code_inheritance_heritage_kind_check_rejects_unknown() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::new(&mut client, "public")?.apply()?;
    let project_id = Uuid::new_v4();
    client.execute(
        "INSERT INTO code_indexed_projects(id) VALUES ($1)",
        &[&project_id],
    )?;
    client.execute(
        "INSERT INTO code_indexed_files(id, project_id, file_path, language, content_hash) \
         VALUES ($1, $2, 'a.rs', 'rust', 'hash-a')",
        &[&Uuid::new_v4(), &project_id],
    )?;
    for kind in ["INHERITS", "EXTENDS", "IMPLEMENTS"] {
        client.execute(
            "INSERT INTO code_inheritance(\
                 project_id, source_name, target_name, heritage_kind, file_path, content_hash, line\
             ) VALUES ($1, 'Derived', 'Base', $2, 'a.rs', 'hash-a', 1)",
            &[&project_id, &kind],
        )?;
    }
    let error = client
        .execute(
            "INSERT INTO code_inheritance(\
                 project_id, source_name, target_name, heritage_kind, file_path, content_hash, line\
             ) VALUES ($1, 'Derived', 'Base', 'MIXIN', 'a.rs', 'hash-a', 2)",
            &[&project_id],
        )
        .expect_err("unknown heritage_kind must fail the CHECK");
    assert_eq!(error.code(), Some(&SqlState::CHECK_VIOLATION));
    Ok(())
}

#[test]
fn code_inheritance_is_in_gcode_postgres_objects() {
    let objects = gcode_postgres_objects("public").expect("external objects");
    let names: BTreeSet<&str> = objects.iter().map(|object| object.name).collect();
    assert!(names.contains("code_inheritance table"));
    assert!(names.contains("idx_cinherit_file index"));
    assert!(names.contains("idx_cinherit_source index"));
    assert!(names.contains("idx_cinherit_target index"));
    let table = objects
        .iter()
        .find(|object| object.name == "code_inheritance table")
        .expect("code_inheritance table object");
    assert_eq!(table.kind, ExternalPostgresObjectKind::Table);
    assert!(table.sql.contains("code_inheritance_unique_target"));
    assert!(table.sql.contains("REFERENCES"));
    assert!(table.sql.contains("ON DELETE CASCADE"));
    assert!(!table.sql.contains("idx_cinherit_file"));
}

#[test]
fn code_inheritance_adoption_rejects_pre_inheritance_and_keeps_existing() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };

    for object in gcode_postgres_objects("public")? {
        if object.name.contains("inheritance") || object.name.contains("cinherit") {
            continue;
        }
        client.batch_execute(&object.sql)?;
    }
    let before: bool = client
        .query_one("SELECT to_regclass('code_inheritance') IS NOT NULL", &[])?
        .get(0);
    assert!(!before, "pre-inheritance schema must omit code_inheritance");
    let error = SchemaRunner::new(&mut client, "public")?
        .apply()
        .expect_err("flattened baseline adoption must reject a partial schema");
    assert!(matches!(
        error,
        SchemaError::Unsupported(message)
            if message.starts_with("cannot adopt code_inheritance; missing required columns:")
    ));

    let Some((_database2, mut existing)) = scratch_database()? else {
        return Ok(());
    };
    for object in gcode_postgres_objects("public")? {
        existing.batch_execute(&object.sql)?;
    }
    SchemaRunner::new(&mut existing, "public")?.apply()?;
    let still: bool = existing
        .query_one("SELECT to_regclass('code_inheritance') IS NOT NULL", &[])?
        .get(0);
    assert!(still, "already-provisioned code_inheritance must be kept");
    Ok(())
}

fn migration_receipt_count(
    client: &mut Client,
    migration: &EmbeddedMigration,
) -> anyhow::Result<i64> {
    Ok(client
        .query_one(
            "SELECT COUNT(*) FROM schema_migrations WHERE version = $1 AND filename = $2 AND checksum = $3",
            &[&migration.version, &migration.filename, &migration.checksum],
        )?
        .get(0))
}

#[test]
fn render_gives_each_non_public_hub_its_own_agent_auth_schema() {
    let sql = "CREATE SCHEMA IF NOT EXISTS gobby_agent_auth;\n\
               CREATE OR REPLACE FUNCTION gobby_agent_auth.heartbeat_daemon() \
               SET search_path = gobby_agent_auth, pg_temp AS $$ \
               SELECT 1 FROM public.machines $$;";
    assert_eq!(auth_schema_for("public"), "gobby_agent_auth");
    assert_eq!(render_sql_for_schema(sql, "public"), sql);

    let rendered = render_sql_for_schema(sql, "gobby_test_1_2_w_abc");
    assert_eq!(
        auth_schema_for("gobby_test_1_2_w_abc"),
        "gobby_test_1_2_w_abc_agent_auth"
    );
    assert!(!rendered.contains("gobby_agent_auth"));
    assert!(!rendered.contains("public."));
    assert!(rendered.contains("CREATE SCHEMA IF NOT EXISTS gobby_test_1_2_w_abc_agent_auth;"));
    assert!(rendered.contains("gobby_test_1_2_w_abc_agent_auth.heartbeat_daemon()"));
    assert!(rendered.contains("search_path = gobby_test_1_2_w_abc_agent_auth, pg_temp"));
    assert!(rendered.contains("FROM gobby_test_1_2_w_abc.machines"));
}

#[test]
fn plan_on_fresh_database_reports_everything_pending_and_writes_nothing() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };

    let report = SchemaRunner::new(&mut client, "public")?.plan()?;

    assert!(report.baseline_pending, "a fresh lineage owes the baseline");
    assert_eq!(report.database_head, 0);
    assert_eq!(
        report.pending_versions,
        MIGRATIONS
            .iter()
            .map(|migration| migration.version)
            .collect::<Vec<_>>()
    );
    let bookkeeping: bool = client
        .query_one("SELECT to_regclass('schema_migrations') IS NOT NULL", &[])?
        .get(0);
    assert!(!bookkeeping, "plan must create no schema bookkeeping");
    Ok(())
}

#[test]
fn plan_after_apply_is_empty() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    install_baseline(&mut client)?;

    let report = SchemaRunner::new(&mut client, "public")?.plan()?;

    assert!(!report.baseline_pending);
    assert!(
        report.pending_versions.is_empty(),
        "{:?}",
        report.pending_versions
    );
    assert_eq!(report.database_head, report.code_head);
    Ok(())
}

#[test]
fn plan_rejects_corrupt_lineage_without_touching_receipts() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    install_baseline(&mut client)?;
    client.execute(
        "UPDATE schema_migrations SET checksum = 'unrecognized' WHERE version = $1",
        &[&BASELINE_VERSION],
    )?;

    let error = SchemaRunner::new(&mut client, "public")?
        .plan()
        .expect_err("an unrecognized lineage must be refused");

    assert!(
        error.to_string().contains("unrecognized schema lineage"),
        "{error}"
    );
    let checksum: String = client
        .query_one(
            "SELECT checksum FROM schema_migrations WHERE version = $1",
            &[&BASELINE_VERSION],
        )?
        .get(0);
    assert_eq!(checksum, "unrecognized", "plan must not repair receipts");
    Ok(())
}

#[test]
fn plan_rejects_newer_database() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    install_baseline(&mut client)?;
    assert!(
        !MIGRATIONS.is_empty(),
        "the embedded registry must carry migrations above the baseline"
    );

    let error = SchemaRunner::with_migrations_for_test(&mut client, "public", &[])?
        .plan()
        .expect_err("a database newer than the runner must be refused");

    assert!(
        error.to_string().contains("is newer than this runner"),
        "{error}"
    );
    Ok(())
}

#[test]
fn plan_does_not_hold_the_apply_lock() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    install_baseline(&mut client)?;

    let _report = SchemaRunner::new(&mut client, "public")?.plan()?;

    // The session-level lock would live on the runner's own connection, so a
    // fresh connection can only take it if plan never acquired it.
    let mut probe = database.connect()?;
    let acquired: bool = probe
        .query_one(
            "SELECT pg_try_advisory_lock(hashtext('postgres_migrations_apply'), 0)",
            &[],
        )?
        .get(0);
    assert!(acquired, "plan must never take the database apply lock");
    probe.query_one(
        "SELECT pg_advisory_unlock(hashtext('postgres_migrations_apply'), 0)",
        &[],
    )?;
    Ok(())
}

#[test]
fn plan_reports_pending_without_verifying_identity() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::with_migrations_for_test(&mut client, "public", &[])?.apply()?;

    // The embedded head is ahead of the database head: the ordinary state of
    // every migration-owing restart and of every cutover.
    let report = SchemaRunner::with_migrations_for_test(&mut client, "public", GUARDED_MIGRATIONS)?
        .plan()?;

    assert!(!report.baseline_pending, "the lineage is already baselined");
    assert_eq!(report.pending_versions, vec![GUARDED_MIGRATION.version]);
    assert!(
        report.database_head < report.code_head,
        "database v{} code v{}",
        report.database_head,
        report.code_head
    );
    Ok(())
}

#[test]
fn reply_waits_resolve_only_on_messages_committed_after_registration() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    install_baseline(&mut client)?;
    assert_runtime_crud_privileges(&mut client, "coordination_waits")?;

    let owner_user_id = Uuid::new_v4();
    let machine_id = Uuid::new_v4();
    let project_id = Uuid::new_v4();
    let owner_session_id = Uuid::new_v4();
    let waiter_session_id = Uuid::new_v4();
    client.execute(
        "INSERT INTO users(id, email, name, password_hash) \
         VALUES ($1, 'reply-wait@example.invalid', 'Reply Wait', 'test-only')",
        &[&owner_user_id],
    )?;
    client.execute(
        "INSERT INTO machines(id, hostname, owner_user_id) VALUES ($1, 'reply-wait', $2)",
        &[&machine_id, &owner_user_id],
    )?;
    client.execute(
        "INSERT INTO projects(id, name) VALUES ($1, 'reply-wait')",
        &[&project_id],
    )?;
    client.execute(
        "INSERT INTO sessions(id, external_id, machine_id, source, project_id) VALUES \
             ($1, 'reply-owner', $3, 'test', $4), \
             ($2, 'reply-waiter', $3, 'test', $4)",
        &[
            &owner_session_id,
            &waiter_session_id,
            &machine_id,
            &project_id,
        ],
    )?;

    // A message the owner already sent belongs to an earlier exchange.
    client.execute(
        "INSERT INTO inter_session_messages(id, from_session, to_session, content, sent_at) \
         VALUES ($1, $2, $3, 'asked and answered', clock_timestamp())",
        &[&Uuid::new_v4(), &owner_session_id, &waiter_session_id],
    )?;

    let wait_id = "reply-wait-1";
    client.execute(
        "INSERT INTO coordination_waits( \
             id, waiter_session_id, owner_session_id, condition_key, reply, expires_at) \
         VALUES ($1, $2, $3, '[null,null]', TRUE, clock_timestamp() + interval '900 seconds')",
        &[&wait_id, &waiter_session_id, &owner_session_id],
    )?;
    client.execute("SELECT resolve_coordination_wait($1)", &[&wait_id])?;
    let outcome: String = client
        .query_one(
            "SELECT outcome FROM coordination_waits WHERE id = $1",
            &[&wait_id],
        )?
        .get(0);
    assert_eq!(
        outcome, "waiting",
        "migration 441 resolves a reply wait on commit order, never on sent_at"
    );

    let reply_message_id = Uuid::new_v4();
    client.execute(
        "INSERT INTO inter_session_messages(id, from_session, to_session, content, sent_at) \
         VALUES ($1, $2, $3, 'use the staging DSN', clock_timestamp())",
        &[&reply_message_id, &owner_session_id, &waiter_session_id],
    )?;
    let resolved = client.query_one(
        "SELECT outcome, message_id FROM coordination_waits WHERE id = $1",
        &[&wait_id],
    )?;
    let outcome: String = resolved.get(0);
    let message_id: String = resolved.get(1);
    assert_eq!(
        outcome, "replied",
        "the next owner message answers the wait"
    );
    assert_eq!(message_id, reply_message_id.to_string());

    let both_conditions = client.execute(
        "INSERT INTO coordination_waits( \
             id, waiter_session_id, owner_session_id, condition_key, coordination_key, reply, \
             expires_at) \
         VALUES ('reply-wait-2', $1, $2, '[\"restart-1\",null]', 'restart-1', TRUE, \
                 clock_timestamp() + interval '900 seconds')",
        &[&waiter_session_id, &owner_session_id],
    );
    assert!(
        both_conditions.is_err(),
        "migration 441 keeps exactly one condition per wait"
    );
    Ok(())
}

#[test]
fn reply_waits_ignore_daemon_receipts_from_the_owner() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    install_baseline(&mut client)?;

    let user_id = Uuid::new_v4();
    let machine_id = Uuid::new_v4();
    let project_id = Uuid::new_v4();
    let child_session_id = Uuid::new_v4();
    let parent_session_id = Uuid::new_v4();
    client.execute(
        "INSERT INTO users(id, email, name, password_hash) \
         VALUES ($1, 'receipt-wait@example.invalid', 'Receipt Wait', 'test-only')",
        &[&user_id],
    )?;
    client.execute(
        "INSERT INTO machines(id, hostname, owner_user_id) VALUES ($1, 'receipt-wait', $2)",
        &[&machine_id, &user_id],
    )?;
    client.execute(
        "INSERT INTO projects(id, name) VALUES ($1, 'receipt-wait')",
        &[&project_id],
    )?;
    client.execute(
        "INSERT INTO sessions(id, external_id, machine_id, source, project_id) VALUES \
             ($1, 'receipt-child', $3, 'test', $4), \
             ($2, 'receipt-parent', $3, 'test', $4)",
        &[
            &child_session_id,
            &parent_session_id,
            &machine_id,
            &project_id,
        ],
    )?;

    // The parent waits for its child's answer.
    let wait_id = "receipt-wait-1";
    client.execute(
        "INSERT INTO coordination_waits( \
             id, waiter_session_id, owner_session_id, condition_key, reply, expires_at) \
         VALUES ($1, $2, $3, '[null,null]', TRUE, clock_timestamp() + interval '900 seconds')",
        &[&wait_id, &parent_session_id, &child_session_id],
    )?;

    // The daemon writes these child-to-parent receipts; the child never authored them.
    for receipt_type in ["agent_started", "agent_recovery"] {
        client.execute(
            "INSERT INTO inter_session_messages( \
                 id, from_session, to_session, content, message_type, sent_at) \
             VALUES ($1, $2, $3, 'daemon receipt', $4, clock_timestamp())",
            &[
                &Uuid::new_v4(),
                &child_session_id,
                &parent_session_id,
                &receipt_type,
            ],
        )?;
        let outcome: String = client
            .query_one(
                "SELECT outcome FROM coordination_waits WHERE id = $1",
                &[&wait_id],
            )?
            .get(0);
        assert_eq!(
            outcome, "waiting",
            "a daemon {receipt_type} receipt is not the owner's reply"
        );
    }

    let reply_message_id = Uuid::new_v4();
    client.execute(
        "INSERT INTO inter_session_messages( \
             id, from_session, to_session, content, message_type, sent_at) \
         VALUES ($1, $2, $3, 'here is the answer', 'message', clock_timestamp())",
        &[&reply_message_id, &child_session_id, &parent_session_id],
    )?;
    let resolved = client.query_one(
        "SELECT outcome, message_id FROM coordination_waits WHERE id = $1",
        &[&wait_id],
    )?;
    let outcome: String = resolved.get(0);
    let message_id: String = resolved.get(1);
    assert_eq!(
        outcome, "replied",
        "the owner's own message answers the wait"
    );
    assert_eq!(message_id, reply_message_id.to_string());
    Ok(())
}

#[test]
fn scratch_database_cleans_tracked_roles_on_unwind() -> anyhow::Result<()> {
    let Some((mut database, mut observer)) = scratch_database()? else {
        return Ok(());
    };
    let role = format!("claim_cleanup_{}", Uuid::new_v4().simple());
    database.track_role(&role);
    observer.batch_execute(&format!("CREATE ROLE {role} NOLOGIN"))?;
    // Observe through the hub after the scratch database and its connections are gone.
    let admin_database: String = database
        .admin
        .query_one("SELECT current_database()", &[])?
        .get(0);
    let mut admin = database.config.clone();
    admin.dbname(&admin_database);
    let mut admin = admin.connect(NoTls)?;
    drop(observer);
    let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _database = database;
        panic!("simulated assertion failure after role creation");
    }));
    assert!(unwind.is_err());
    let remains: bool = admin
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = $1)",
            &[&role],
        )?
        .get(0);
    // Keep the RED run isolated too, even before teardown is implemented.
    admin.batch_execute(&format!("DROP ROLE IF EXISTS {role}"))?;
    assert!(
        !remains,
        "scratch teardown must remove its tracked role on panic"
    );
    Ok(())
}

const INTERACTIVE_ISSUE_SQL: &str = "SELECT role_name::TEXT \
     FROM gobby_agent_auth.issue_or_reuse_interactive_principal( \
         $1, $2, $3, $4, clock_timestamp() + INTERVAL '10 minutes', $5, $6 \
     )";

fn insert_interactive_fixture(
    client: &mut Client,
    label: &str,
) -> anyhow::Result<(Uuid, Uuid, Uuid)> {
    let owner_user_id = Uuid::new_v4();
    let machine_id = Uuid::new_v4();
    let project_id = Uuid::new_v4();
    let session_id = Uuid::new_v4();
    client.execute(
        "INSERT INTO users(id, email, name, password_hash) \
         VALUES ($1, $2, 'Role Claim', 'test-only')",
        &[&owner_user_id, &format!("{label}@example.invalid")],
    )?;
    client.execute(
        "INSERT INTO machines(id, hostname, owner_user_id) VALUES ($1, $2, $3)",
        &[&machine_id, &label, &owner_user_id],
    )?;
    client.execute(
        "INSERT INTO projects(id, name) VALUES ($1, $2)",
        &[&project_id, &label],
    )?;
    client.execute(
        "INSERT INTO project_checkouts(machine_id, project_id, root_path) \
         VALUES ($1, $2, $3)",
        &[&machine_id, &project_id, &format!("/tmp/gobby-{label}")],
    )?;
    client.execute(
        "INSERT INTO sessions(id, external_id, machine_id, source, project_id) \
         VALUES ($1, $2, $3, 'test', $4)",
        &[&session_id, &label, &machine_id, &project_id],
    )?;
    Ok((machine_id, project_id, session_id))
}

fn issue_interactive_role(
    client: &mut Client,
    token: &str,
    (machine_id, project_id, session_id): (Uuid, Uuid, Uuid),
    password: &str,
) -> Result<String, postgres::Error> {
    let row = client.query_one(
        INTERACTIVE_ISSUE_SQL,
        &[
            &token,
            &machine_id,
            &project_id,
            &session_id,
            &password,
            &None::<Uuid>,
        ],
    )?;
    Ok(row.get(0))
}

fn role_marker(client: &mut Client, role: &str) -> anyhow::Result<Option<String>> {
    Ok(client
        .query_one(
            "SELECT shobj_description(role.oid, 'pg_authid') \
             FROM pg_roles AS role WHERE role.rolname = $1",
            &[&role],
        )?
        .get(0))
}

#[test]
fn claim_principal_role_owner_is_not_attachable_by_other_roles() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((mut database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::new(&mut client, "public")?.apply()?;
    let probe_role = format!("claim_probe_{}", Uuid::new_v4().simple());
    database.track_role(&probe_role);
    let probe_password = format!("claim-probe-{}", Uuid::new_v4().simple());
    client.batch_execute(&format!(
        "CREATE ROLE {probe_role} LOGIN PASSWORD '{probe_password}' NOSUPERUSER; \
         GRANT USAGE ON SCHEMA gobby_agent_auth TO {probe_role}; \
         GRANT CONNECT, TEMPORARY ON DATABASE {} TO {probe_role}",
        database.name
    ))?;
    let may_execute: bool = client
        .query_one(
            "SELECT has_function_privilege($1::TEXT, \
             'gobby_agent_auth.claim_principal_role_owner()', 'EXECUTE')",
            &[&probe_role],
        )?
        .get(0);
    assert!(
        !may_execute,
        "PUBLIC EXECUTE must be revoked from the claim"
    );
    let may_mark: bool = client
        .query_one(
            "SELECT has_function_privilege($1::TEXT, \
             'gobby_agent_auth.role_owner_marker()', 'EXECUTE')",
            &[&probe_role],
        )?
        .get(0);
    assert!(!may_mark, "PUBLIC EXECUTE must be revoked from the marker");

    let mut probe = database.connect_as(&probe_role, &probe_password)?;
    let attach = probe
        .batch_execute(
            "CREATE TEMP TABLE claim_probe_rows (role_name text); \
             CREATE TRIGGER claim_probe_row AFTER INSERT ON claim_probe_rows \
                 FOR EACH ROW EXECUTE FUNCTION gobby_agent_auth.claim_principal_role_owner()",
        )
        .expect_err("a non-owner must not attach the role-owner claim");
    assert_eq!(attach.code(), Some(&SqlState::INSUFFICIENT_PRIVILEGE));
    Ok(())
}

#[test]
fn claim_principal_role_owner_refuses_tables_other_than_principal_bindings() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((mut database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::new(&mut client, "public")?.apply()?;
    let bystander = format!("claim_bystander_{}", Uuid::new_v4().simple());
    database.track_role(&bystander);
    client.batch_execute(&format!(
        "CREATE ROLE {bystander} NOLOGIN; \
         GRANT TEMPORARY ON DATABASE {} TO gobby_agent_issuer; \
         SET ROLE gobby_agent_issuer; \
         CREATE TEMP TABLE claim_guard_rows (role_name text); \
         CREATE TRIGGER claim_guard_row AFTER INSERT ON claim_guard_rows \
             FOR EACH ROW EXECUTE FUNCTION gobby_agent_auth.claim_principal_role_owner(); \
         RESET ROLE",
        database.name
    ))?;

    let error = client
        .execute(
            "INSERT INTO claim_guard_rows(role_name) VALUES ($1)",
            &[&bystander],
        )
        .expect_err("the claim must refuse any table but principal_bindings");
    assert!(
        error
            .as_db_error()
            .is_some_and(|db| db.message().contains("runs only on")),
        "unexpected error: {error}"
    );
    assert_eq!(role_marker(&mut client, &bystander)?, None);
    Ok(())
}

#[test]
fn migration_492_claims_roles_bound_before_it_landed() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((mut database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    let migration_index = MIGRATIONS
        .iter()
        .position(|migration| migration.version == 492)
        .expect("scope role sweeps migration must stay registered");
    SchemaRunner::with_migrations_for_test(&mut client, "public", &MIGRATIONS[..migration_index])?
        .apply()?;
    let fixture = insert_interactive_fixture(&mut client, "claim-backfill")?;
    let token = format!("claim-backfill-{}", Uuid::new_v4().simple());
    let bound_role = issue_interactive_role(&mut client, &token, fixture, "backfill-pass")?;
    database.track_role(&bound_role);
    let foreign_role = issue_interactive_role(
        &mut client,
        &format!("{token}-foreign"),
        fixture,
        "foreign-pass",
    )?;
    database.track_role(&foreign_role);
    client.batch_execute(&format!(
        "COMMENT ON ROLE {foreign_role} IS 'elsewhere:other_agent_auth'"
    ))?;
    let unbound = format!("claim_unbound_{}", Uuid::new_v4().simple());
    database.track_role(&unbound);
    client.batch_execute(&format!("CREATE ROLE {unbound} NOLOGIN"))?;
    assert_eq!(role_marker(&mut client, &bound_role)?, None);

    SchemaRunner::new(&mut client, "public")?.apply()?;

    let expected: String = client
        .query_one("SELECT gobby_agent_auth.role_owner_marker()", &[])?
        .get(0);
    assert_eq!(role_marker(&mut client, &bound_role)?, Some(expected));
    assert_eq!(
        role_marker(&mut client, &foreign_role)?,
        Some("elsewhere:other_agent_auth".to_owned()),
        "a marker another hub wrote is kept"
    );
    assert_eq!(
        role_marker(&mut client, &unbound)?,
        None,
        "an unbound role has no owner to claim it for"
    );
    Ok(())
}

#[test]
fn foreign_unmarked_derived_role_survives_a_colliding_issuance() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((mut database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::new(&mut client, "public")?.apply()?;
    let fixture = insert_interactive_fixture(&mut client, "claim-collision")?;
    let token = format!("claim-collision-{}", Uuid::new_v4().simple());
    let (machine_id, project_id, _) = fixture;
    let derived: String = client
        .query_one(
            "SELECT gobby_agent_auth.interactive_role_name($1, $2, $3, 1)::TEXT",
            &[&token, &machine_id, &project_id],
        )?
        .get(0);
    let password = format!("foreign-{}", Uuid::new_v4().simple());
    database.track_role(&derived);
    client.batch_execute(&format!(
        "CREATE ROLE {derived} LOGIN PASSWORD '{password}' NOSUPERUSER; \
         GRANT gobby_gcode_capability TO {derived}"
    ))?;

    let error = issue_interactive_role(&mut client, &token, fixture, "replacement-pass")
        .expect_err("an unmarked role of the derived name must not be dropped");
    assert_eq!(error.code(), Some(&SqlState::DUPLICATE_OBJECT));

    let row = client.query_one(
        "SELECT role.rolcanlogin, \
             pg_has_role(role.rolname, 'gobby_gcode_capability', 'MEMBER') \
         FROM pg_roles AS role WHERE role.rolname = $1",
        &[&derived],
    )?;
    assert!(row.get::<_, bool>(0), "the foreign role keeps LOGIN");
    assert!(
        row.get::<_, bool>(1),
        "the foreign role keeps gobby_gcode_capability membership"
    );
    assert_eq!(role_marker(&mut client, &derived)?, None);
    let mut foreign = database.connect_as(&derived, &password)?;
    foreign.query_one("SELECT 1", &[])?;
    Ok(())
}

#[test]
fn cron_output_columns_preserve_historical_runs() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        anyhow::bail!("cron migration requires an isolated test hub");
    };
    let prior = MIGRATIONS.partition_point(|migration| migration.version <= 513);
    SchemaRunner::with_migrations_for_test(&mut client, "public", &MIGRATIONS[..prior])?.apply()?;
    client.batch_execute(
        "INSERT INTO users (id, email, name, password_hash) VALUES
           ('20000000-0000-4000-8000-000000000001', 'cron@test.invalid', 'cron', 'test');
         INSERT INTO machines (id, hostname, owner_user_id) VALUES
           ('20000000-0000-4000-8000-000000000002', 'cron-test',
            '20000000-0000-4000-8000-000000000001');
         INSERT INTO projects (id, name) VALUES
           ('20000000-0000-4000-8000-000000000003', 'cron-test');
         INSERT INTO cron_jobs (id, project_id, name, schedule_type, action_type, action_config)
         VALUES ('20000000-0000-4000-8000-000000000004',
                 '20000000-0000-4000-8000-000000000003', 'historical', 'interval', 'shell', '{}');
         INSERT INTO cron_runs (id, cron_job_id, machine_id, triggered_at, completed_at, status, output)
         VALUES ('20000000-0000-4000-8000-000000000005',
                 '20000000-0000-4000-8000-000000000004', '20000000-0000-4000-8000-000000000002',
                 '2026-01-01T00:00:00Z', '2026-01-01T00:00:01Z', 'completed', 'legacy output');",
    )?;
    let report = SchemaRunner::new(&mut client, "public")?.apply()?;
    assert!(!report.baseline_applied);
    let row = client.query_one(
        "SELECT status, output, output_bytes_seen, output_raw_ref, output_truncated
         FROM cron_runs WHERE id = '20000000-0000-4000-8000-000000000005'",
        &[],
    )?;
    assert_eq!(row.get::<_, &str>(0), "completed");
    assert_eq!(row.get::<_, &str>(1), "legacy output");
    assert_eq!(row.get::<_, Option<i64>>(2), None);
    assert_eq!(row.get::<_, Option<&str>>(3), None);
    assert_eq!(row.get::<_, Option<bool>>(4), None);
    SchemaRunner::new(&mut client, "public")?.verify()?;
    Ok(())
}
