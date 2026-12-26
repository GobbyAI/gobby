#![cfg(feature = "postgres")]

use std::env;
use std::sync::Mutex;

use gobby_core::schema::{
    CATALOG_MANIFEST_JSON, SchemaRunner, catalog_manifest, render_catalog_manifest, schema_identity,
};
use gobby_test_support::hub_guard::{DbUrlError, database_url_with_env};
use postgres::error::SqlState;
use postgres::{Client, Config, NoTls};
use uuid::Uuid;

#[path = "code_index_write_fence_schema.rs"]
mod code_index_write_fence_schema;
#[path = "project_update_schema.rs"]
mod project_update_schema;

const TEST_HUB: &str = "postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test";
const LIVE_HUB: &str = "postgresql://gobby:gobby@localhost:60891/gobby";

/// The one environment read of this file: `DATABASE_URL` through the shared guard entry.
fn database_url_from(env: &dyn Fn(&str) -> Option<String>) -> Result<String, DbUrlError> {
    database_url_with_env(env)
}

/// The test hub from the process environment, or `None` after printing a skip line.
fn test_database_url() -> Option<String> {
    match database_url_from(&|name| env::var(name).ok()) {
        Ok(url) => Some(url),
        Err(DbUrlError::Unset) => {
            eprintln!("DATABASE_URL is unset; skipping PostgreSQL schema test");
            None
        }
        Err(error) => panic!("{error}"),
    }
}

#[test]
fn database_url_comes_from_the_shared_entry() {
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

static DATABASE_TEST_LOCK: Mutex<()> = Mutex::new(());

struct ScratchDatabase {
    admin: Client,
    name: String,
}

impl ScratchDatabase {
    fn create(database_url: &str) -> anyhow::Result<(Self, Client)> {
        let config: Config = database_url.parse()?;
        let mut admin = config.connect(NoTls)?;
        let name = format!("gcore_schema_{}", Uuid::new_v4().simple());
        admin.batch_execute(&format!("CREATE DATABASE {name}"))?;

        let mut scratch_config = config;
        scratch_config.dbname(&name);
        let mut client = scratch_config.connect(NoTls)?;
        client.batch_execute("CREATE EXTENSION IF NOT EXISTS pg_search")?;
        Ok((Self { admin, name }, client))
    }
}

impl Drop for ScratchDatabase {
    fn drop(&mut self) {
        let _ = self.admin.batch_execute(&format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            self.name
        ));
    }
}

fn scratch_database() -> anyhow::Result<Option<(ScratchDatabase, Client)>> {
    let Some(database_url) = test_database_url() else {
        return Ok(None);
    };
    ScratchDatabase::create(&database_url).map(Some)
}

#[test]
fn embedded_runner_applies_fresh_and_idempotently() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };

    let first = SchemaRunner::new(&mut client, "public")?
        .with_catalog_lock_wait(
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
        )
        .apply()?;
    assert!(first.baseline_applied);
    let identity = schema_identity();
    assert_eq!(
        first.migrations_applied,
        usize::try_from(identity.latest_asset.version - identity.baseline.version)?,
    );
    let baseline_receipts: i64 = client.query_one(
        "SELECT COUNT(*) FROM schema_migrations WHERE version = 420 AND filename = 'baseline@420'",
        &[],
    )?.get(0);
    assert_eq!(baseline_receipts, 1);
    let revision_table: Option<String> = client
        .query_one(
            "SELECT to_regclass('public.session_summary_revisions')::text",
            &[],
        )?
        .get(0);
    assert!(revision_table.is_none());
    let revision_column: bool = client
        .query_one(
            "SELECT EXISTS (
                SELECT 1
                FROM information_schema.columns
                WHERE table_schema = 'public'
                  AND table_name = 'sessions'
                  AND column_name = 'summary_revision_id'
            )",
            &[],
        )?
        .get(0);
    assert!(!revision_column);

    let second = SchemaRunner::new(&mut client, "public")?
        .with_catalog_lock_wait(
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
        )
        .apply()?;
    assert!(!second.baseline_applied);
    assert_eq!(second.migrations_applied, 0);
    Ok(())
}

#[test]
fn named_schema_apply_and_verify_are_isolated() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };

    let mut runner = SchemaRunner::new(&mut client, "tenant_schema")?.with_catalog_lock_wait(
        SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
        SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
    );
    let first = runner.apply()?;
    let second = runner.apply()?;
    let verified = runner.verify()?;
    assert!(first.baseline_applied);
    assert!(!second.baseline_applied);
    assert!(verified.checked_catalog_objects > 0);

    let tenant_tasks: bool = client
        .query_one("SELECT to_regclass('tenant_schema.tasks') IS NOT NULL", &[])?
        .get(0);
    let public_tasks: bool = client
        .query_one("SELECT to_regclass('public.tasks') IS NOT NULL", &[])?
        .get(0);
    assert!(tenant_tasks);
    assert!(!public_tasks);
    Ok(())
}

#[test]
fn migration_retires_maintenance_epochs_and_login_guard() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::new(&mut client, "public")?
        .with_catalog_lock_wait(
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
        )
        .apply()?;
    for relation in ["public.maintenance_epochs", "public.destructive_batches"] {
        let found: Option<String> = client
            .query_one("SELECT to_regclass($1)::text", &[&relation])?
            .get(0);
        assert!(found.is_none(), "{relation} must be dropped");
    }
    let guard: Option<String> = client
        .query_one(
            "SELECT to_regprocedure('public.gobby_maintenance_epoch_login_guard()')::text",
            &[],
        )?
        .get(0);
    assert!(guard.is_none());
    let triggers: i64 = client
        .query_one(
            "SELECT count(*) FROM pg_event_trigger
             WHERE evtname LIKE 'gobby_maintenance_epoch_login_%'",
            &[],
        )?
        .get(0);
    assert_eq!(triggers, 0);
    Ok(())
}

#[test]
fn catalog_identity_ignores_column_ordinals() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    client.batch_execute(
        "CREATE SCHEMA first_order;
         CREATE TABLE first_order.sample (id uuid NOT NULL, detail text);
         CREATE FUNCTION first_order.stable_label() RETURNS text
             LANGUAGE sql IMMUTABLE AS $$
             -- Function-body comments are not executable schema semantics.
             SELECT 'stable'::text;
             $$;
         CREATE SCHEMA last_order;
         CREATE TABLE last_order.sample (detail text, id uuid NOT NULL);
         CREATE FUNCTION last_order.stable_label() RETURNS text
             LANGUAGE sql IMMUTABLE AS $$
             SELECT 'stable'::text;
             $$;
         CREATE EXTENSION pgcrypto WITH SCHEMA first_order;",
    )?;

    let first = catalog_manifest(&mut client, "first_order")?;
    let last = catalog_manifest(&mut client, "last_order")?;
    assert_eq!(first, last);
    client.batch_execute(
        "CREATE TABLE first_order.gwiki_external_projection (id uuid PRIMARY KEY)",
    )?;
    let with_retired_projection = catalog_manifest(&mut client, "first_order")?;
    assert_ne!(with_retired_projection, last);
    assert!(
        with_retired_projection
            .columns
            .iter()
            .any(|entry| { entry.name == "gwiki_external_projection.id" })
    );
    assert!(
        first
            .constraints
            .iter()
            .all(|entry| !entry.name.ends_with("_not_null"))
    );
    Ok(())
}

#[test]
fn auth_function_catalog_is_schema_qualified_and_excludes_extensions() -> anyhow::Result<()> {
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    for schema in ["first_hub", "second_hub"] {
        client.batch_execute(&format!(
            "CREATE SCHEMA {schema}; CREATE SCHEMA {schema}_agent_auth;
             CREATE TABLE {schema}.sample (id integer);
             CREATE FUNCTION {schema}.sample(value integer) RETURNS integer
                 LANGUAGE sql AS $$ SELECT value $$;
             CREATE FUNCTION {schema}_agent_auth.sample(value integer) RETURNS integer
                 LANGUAGE sql SECURITY DEFINER
                 SET search_path TO '{schema}_agent_auth', 'pg_temp'
                 AS $$ SELECT id FROM {schema}.sample WHERE id = value $$;"
        ))?;
    }
    client.batch_execute("CREATE EXTENSION pgcrypto WITH SCHEMA first_hub_agent_auth")?;
    let first = catalog_manifest(&mut client, "first_hub")?;
    let second = catalog_manifest(&mut client, "second_hub")?;
    assert_eq!(first, second);
    assert_eq!(first.functions.len(), 2);
    assert_eq!(
        first.functions[0].name,
        "$auth_schema.sample(value integer)"
    );
    assert_eq!(first.functions[1].name, "$schema.sample(value integer)");
    assert!(first.functions[0].definition.contains("SECURITY DEFINER"));
    assert!(
        first.functions[0]
            .definition
            .contains("'$auth_schema', 'pg_temp'")
    );
    client.batch_execute(
        "CREATE OR REPLACE FUNCTION first_hub_agent_auth.sample(value integer) RETURNS integer
             LANGUAGE sql SECURITY DEFINER AS $$ SELECT value + 1 $$;",
    )?;
    assert_ne!(catalog_manifest(&mut client, "first_hub")?, first);
    assert_eq!(catalog_manifest(&mut client, "second_hub")?, second);
    Ok(())
}

#[test]
fn verify_accepts_historical_auth_body_indentation() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    for (schema, auth_schema) in [
        ("public", "gobby_agent_auth"),
        ("history_hub", "history_hub_agent_auth"),
    ] {
        SchemaRunner::new(&mut client, schema)?
            .with_catalog_lock_wait(
                SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            )
            .apply()?;
        let definition: String = client
            .query_one(
                "SELECT pg_get_functiondef(p.oid) FROM pg_proc p
             JOIN pg_namespace n ON n.oid = p.pronamespace
             WHERE n.nspname = $1 AND p.proname = 'resolve_tool_session'",
                &[&auth_schema],
            )?
            .get(0);
        let historical = definition
            .replace("\n    ", "\n            ")
            .replace("\n$function$", "\n            $function$");
        assert_ne!(historical, definition);
        client.batch_execute(&historical)?;
        SchemaRunner::new(&mut client, schema)?.verify()?;
        client.batch_execute("BEGIN")?;
        client.batch_execute(&historical.replace("'active'", "'inactive'"))?;
        let error = SchemaRunner::new(&mut client, schema)?
            .verify()
            .expect_err("quoted body changes still fail after indentation normalization");
        assert!(error.to_string().contains("resolve_tool_session"));
        client.batch_execute("ROLLBACK")?;
    }
    Ok(())
}

#[test]
fn verify_detects_auth_function_body_signature_and_security_drift() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::new(&mut client, "public")?
        .with_catalog_lock_wait(
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
        )
        .apply()?;
    SchemaRunner::new(&mut client, "public")?.verify()?;
    for mutation in [
        "CREATE OR REPLACE FUNCTION gobby_agent_auth.current_machine_id() RETURNS uuid
             LANGUAGE sql SECURITY DEFINER AS $$ SELECT NULL::uuid $$",
        "ALTER FUNCTION gobby_agent_auth.current_machine_id() SECURITY INVOKER",
        "ALTER FUNCTION gobby_agent_auth.current_machine_id() SET search_path TO public",
        "CREATE FUNCTION gobby_agent_auth.current_machine_id(value text) RETURNS uuid
             LANGUAGE sql AS $$ SELECT value::uuid $$",
    ] {
        client.batch_execute("BEGIN")?;
        client.batch_execute(mutation)?;
        let error = SchemaRunner::new(&mut client, "public")?
            .verify()
            .expect_err("auth function drift must fail verification");
        assert!(
            error
                .to_string()
                .contains("function:$auth_schema.current_machine_id"),
            "{mutation}: {error}"
        );
        client.batch_execute("ROLLBACK")?;
    }
    SchemaRunner::new(&mut client, "public")?.verify()?;
    Ok(())
}

#[test]
fn catalog_keeps_comment_like_function_literals() -> anyhow::Result<()> {
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    client.batch_execute(
        "CREATE SCHEMA literal_hub; CREATE SCHEMA literal_hub_agent_auth;
         CREATE FUNCTION literal_hub_agent_auth.literal() RETURNS text LANGUAGE sql
             AS $body$ SELECT 'line one
-- meaningful literal
line three' $body$;",
    )?;
    let first = catalog_manifest(&mut client, "literal_hub")?;
    assert!(
        first.functions[0]
            .definition
            .contains("-- meaningful literal")
    );
    client.batch_execute(
        "CREATE OR REPLACE FUNCTION literal_hub_agent_auth.literal() RETURNS text LANGUAGE sql
             AS $body$ SELECT 'line one
-- changed literal
line three' $body$;",
    )?;
    assert_ne!(catalog_manifest(&mut client, "literal_hub")?, first);
    Ok(())
}

#[test]
fn verify_accepts_runtime_mutation_of_seed_fields() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::new(&mut client, "public")?
        .with_catalog_lock_wait(
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
        )
        .apply()?;
    client.batch_execute(
        "UPDATE projects
         SET deleted_at = '2026-01-01T00:00:00Z'
         WHERE id = '00000000-0000-0000-0000-000000060887';
         UPDATE sessions
            SET status = 'ended', message_count = 9
          WHERE id = '00000000-0000-0000-0000-000000000001';",
    )?;

    SchemaRunner::new(&mut client, "public")?.verify()?;
    Ok(())
}

#[test]
fn catalog_manifest_is_fresh_for_embedded_assets() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let database_url = database_url_from(&|name| env::var(name).ok()).map_err(|error| {
        anyhow::anyhow!(
            "catalog_manifest_is_fresh_for_embedded_assets requires \
             DATABASE_URL; catalog freshness cannot be skipped: {error}"
        )
    })?;
    if let Ok(expected) = env::var("GOBBY_EXPECTED_SCHEMA_IDENTITY") {
        let expected: serde_json::Value = serde_json::from_str(&expected)?;
        let observed =
            serde_json::to_value(gobby_core::schema::SchemaIdentityContract::embedded())?;
        assert_eq!(
            observed, expected,
            "freshness test assets differ from cutover candidate"
        );
    }
    let (_database, mut client) = ScratchDatabase::create(&database_url)?;
    SchemaRunner::new(&mut client, "public")?
        .with_catalog_lock_wait(
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
        )
        .apply()?;

    let generated = render_catalog_manifest(&catalog_manifest(&mut client, "public")?)?;
    let checked_in = include_str!("../assets/schema/catalog.manifest.json");
    if env::var_os("UPDATE_GCORE_SCHEMA_MANIFEST").is_some() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("assets/schema/catalog.manifest.json");
        std::fs::write(path, generated)?;
        return Ok(());
    }
    assert_eq!(generated, checked_in, "catalog manifest is stale");
    Ok(())
}

#[test]
fn migration_drops_stored_session_titles() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::new(&mut client, "public")?
        .with_catalog_lock_wait(
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
        )
        .apply()?;
    let stored_title_columns: i64 = client
        .query_one(
            "SELECT count(*) FROM information_schema.columns \
             WHERE table_schema = 'public' AND table_name = 'sessions' \
             AND column_name IN ('title', 'title_source')",
            &[],
        )?
        .get(0);
    assert_eq!(stored_title_columns, 0);
    Ok(())
}

#[test]
fn migration_refuses_control_characters_in_status_line() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::new(&mut client, "public")?
        .with_catalog_lock_wait(
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
        )
        .apply()?;
    client.batch_execute(
        "
        INSERT INTO users (id, email, name, password_hash)
        VALUES ('99999999-9999-4999-8999-999999999999', 'schema@test.local', 'schema-test', 'x');
        INSERT INTO machines (id, hostname, owner_user_id)
        VALUES (
            'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa',
            'status-line-test',
            '99999999-9999-4999-8999-999999999999'
        );
        INSERT INTO projects (id, name)
        VALUES ('bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb', 'status-line-test');
        INSERT INTO sessions (id, external_id, machine_id, source, project_id)
        VALUES (
            'cccccccc-cccc-4ccc-8ccc-cccccccccccc',
            'status-line-test',
            'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa',
            'test',
            'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb'
        );
        ",
    )?;
    for value in [
        "\u{1b}[31mred\u{1b}[0m",
        "bell\u{7}",
        "carriage\rreturn",
        "tab\tstop",
        "c1\u{85}next",
        "delete\u{7f}",
    ] {
        let refused = client.execute(
            "UPDATE sessions SET status_line = $1 \
             WHERE id = 'cccccccc-cccc-4ccc-8ccc-cccccccccccc'",
            &[&value],
        );
        let Err(error) = refused else {
            panic!("control character was stored: {value:?}");
        };
        assert_eq!(
            error.code(),
            Some(&SqlState::CHECK_VIOLATION),
            "{value:?} must fail the status_line check: {error}"
        );
    }
    client.execute(
        "UPDATE sessions SET status_line = $1 \
         WHERE id = 'cccccccc-cccc-4ccc-8ccc-cccccccccccc'",
        &[&"Reviewing the ticker"],
    )?;
    let stored: String = client
        .query_one(
            "SELECT status_line FROM sessions \
             WHERE id = 'cccccccc-cccc-4ccc-8ccc-cccccccccccc'",
            &[],
        )?
        .get(0);
    assert_eq!(stored, "Reviewing the ticker");
    Ok(())
}

#[test]
fn migration_retires_ask_artifacts_and_index() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::new(&mut client, "public")?
        .with_catalog_lock_wait(
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
        )
        .apply()?;
    let table: Option<String> = client
        .query_one("SELECT to_regclass('public.ask_artifacts')::text", &[])?
        .get(0);
    assert!(table.is_none());
    let index: Option<String> = client
        .query_one(
            "SELECT to_regclass('public.idx_ask_terminal_retention')::text",
            &[],
        )?
        .get(0);
    assert!(index.is_none());
    Ok(())
}

#[test]
fn migration_adds_api_keys_and_machine_liveness_columns() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::new(&mut client, "public")?
        .with_catalog_lock_wait(
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
        )
        .apply()?;
    let columns: Vec<String> = client
        .query(
            "SELECT column_name::text FROM information_schema.columns \
             WHERE table_schema = 'public' AND table_name = 'api_keys' ORDER BY column_name",
            &[],
        )?
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(
        columns,
        [
            "created_at",
            "id",
            "key_hash",
            "key_hint",
            "label",
            "last_used_at",
            "machine_id",
            "revoked_at",
            "user_id",
        ]
    );
    let index: Option<String> = client
        .query_one(
            "SELECT to_regclass('public.idx_api_keys_machine')::text",
            &[],
        )?
        .get(0);
    assert_eq!(index.as_deref(), Some("idx_api_keys_machine"));
    let machine_columns: i64 = client
        .query_one(
            "SELECT count(*) FROM information_schema.columns WHERE table_schema = 'public' \
             AND table_name = 'machines' AND column_name IN ('last_heartbeat_at', 'node_version')",
            &[],
        )?
        .get(0);
    assert_eq!(machine_columns, 2);
    Ok(())
}

#[test]
fn validation_run_records_enforce_outcomes_reuse_and_runtime_grants() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::new(&mut client, "public")?
        .with_catalog_lock_wait(
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
        )
        .apply()?;

    let insert = "INSERT INTO public.validation_run_records \
        (id, project_id, session_id, agent_run_id, argv, cwd, repo_root, \
         started_at, completed_at, outcome, exit_code, reusable, not_reusable_reason) \
        VALUES (gen_random_uuid(), gen_random_uuid(), gen_random_uuid(), 'run', \
                '[\"uv\",\"run\",\"pytest\"]', '/repo', '/repo', now(), now(), $1, $2, $3, $4)";
    for (outcome, exit_code) in [
        ("passed", Some(0_i32)),
        ("failed", Some(1_i32)),
        ("timed_out", None),
        ("interrupted", None),
    ] {
        assert_eq!(
            client.execute(insert, &[&outcome, &exit_code, &true, &None::<String>])?,
            1
        );
    }
    assert_eq!(
        client.execute(
            insert,
            &[&"passed", &Some(0_i32), &false, &Some("dirty tree")]
        )?,
        1
    );
    for (outcome, exit_code, reusable, reason) in [
        ("unknown", Some(0_i32), true, None),
        ("passed", Some(0_i32), false, None),
        ("passed", Some(0_i32), true, Some("dirty tree")),
        ("timed_out", Some(0_i32), false, Some("timeout")),
        ("interrupted", Some(1_i32), false, Some("interrupt")),
    ] {
        let error = client
            .execute(insert, &[&outcome, &exit_code, &reusable, &reason])
            .expect_err("invalid run record must fail a CHECK constraint");
        assert_eq!(
            error.code(),
            Some(&postgres::error::SqlState::CHECK_VIOLATION)
        );
    }

    for privilege in ["SELECT", "INSERT", "DELETE"] {
        let allowed: bool = client
            .query_one(
                "SELECT has_table_privilege('gobby_daemon_runtime', \
                 'public.validation_run_records', $1)",
                &[&privilege],
            )?
            .get(0);
        assert!(allowed, "runtime needs {privilege}");
    }
    let runtime_update: bool = client
        .query_one(
            "SELECT has_table_privilege('gobby_daemon_runtime', \
             'public.validation_run_records', 'UPDATE')",
            &[],
        )?
        .get(0);
    assert!(!runtime_update, "completed run records must not be updated");
    let public_grants: i64 = client
        .query_one(
            "SELECT count(*) FROM pg_class c, LATERAL aclexplode(c.relacl) a \
             WHERE c.oid = 'public.validation_run_records'::regclass AND a.grantee = 0",
            &[],
        )?
        .get(0);
    assert_eq!(public_grants, 0);
    let index: String = client
        .query_one(
            "SELECT pg_get_indexdef('public.validation_run_records_project_completed'::regclass)",
            &[],
        )?
        .get(0);
    assert!(index.ends_with("USING btree (project_id, completed_at DESC)"));
    Ok(())
}

#[test]
fn baseline_enforces_workspace_session_machine_ownership() -> anyhow::Result<()> {
    let manifest: serde_json::Value = serde_json::from_str(CATALOG_MANIFEST_JSON)?;
    let entries = |kind: &str| {
        manifest[kind]
            .as_array()
            .expect("catalog entry kind must be an array")
    };
    let definition = |kind: &str, name: &str| {
        entries(kind)
            .iter()
            .find(|entry| entry["name"] == name)
            .unwrap_or_else(|| panic!("missing {kind} entry {name}"))["definition"]
            .as_str()
            .expect("catalog definition must be a string")
    };

    assert_eq!(
        definition("columns", "sessions.machine_id"),
        "uuid|uuid|NO||NEVER"
    );
    assert_eq!(
        definition("constraints", "sessions.sessions_id_machine_id_key"),
        "UNIQUE (id, machine_id)"
    );
    assert_eq!(
        definition(
            "constraints",
            "worktrees.worktrees_agent_session_id_machine_id_fkey"
        ),
        "FOREIGN KEY (agent_session_id, machine_id) REFERENCES sessions(id, machine_id) \
ON DELETE SET NULL (agent_session_id) DEFERRABLE"
    );
    assert_eq!(
        definition(
            "constraints",
            "clones.clones_agent_session_id_machine_id_fkey"
        ),
        "FOREIGN KEY (agent_session_id, machine_id) REFERENCES sessions(id, machine_id) \
ON DELETE SET NULL (agent_session_id) DEFERRABLE"
    );
    Ok(())
}

#[test]
fn verify_contract_detects_workspace_constraint_drift() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::new(&mut client, "public")?
        .with_catalog_lock_wait(
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
        )
        .apply()?;

    for mutation in [
        "ALTER TABLE sessions RENAME CONSTRAINT sessions_id_machine_id_key \
TO sessions_id_machine_id_key_renamed",
        "ALTER TABLE worktrees DROP CONSTRAINT worktrees_agent_session_id_machine_id_fkey",
        "ALTER TABLE clones DROP CONSTRAINT clones_agent_session_id_machine_id_fkey; \
ALTER TABLE clones ADD CONSTRAINT clones_agent_session_id_machine_id_fkey \
FOREIGN KEY (agent_session_id, machine_id) REFERENCES sessions(id, machine_id) \
ON DELETE CASCADE DEFERRABLE INITIALLY IMMEDIATE",
    ] {
        client.batch_execute("BEGIN")?;
        client.batch_execute(mutation)?;
        let error = SchemaRunner::new(&mut client, "public")?
            .verify()
            .expect_err("workspace constraint drift must fail verification");
        assert!(error.to_string().contains("catalog"), "{mutation}: {error}");
        client.batch_execute("ROLLBACK")?;
    }
    Ok(())
}

#[test]
fn verify_contract_detects_catalog_seed_and_bookkeeping_drift() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::new(&mut client, "public")?
        .with_catalog_lock_wait(
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
        )
        .apply()?;
    SchemaRunner::new(&mut client, "public")?.verify()?;

    for mutation in [
        "DROP INDEX idx_projects_name",
        "ALTER TABLE projects DROP CONSTRAINT projects_pkey CASCADE",
        "ALTER TABLE projects DROP COLUMN created_at",
    ] {
        client.batch_execute("BEGIN")?;
        client.batch_execute(mutation)?;
        let error = SchemaRunner::new(&mut client, "public")?
            .verify()
            .expect_err("catalog drift must fail verification");
        assert!(error.to_string().contains("catalog"), "{mutation}: {error}");
        client.batch_execute("ROLLBACK")?;
    }

    client.batch_execute("BEGIN")?;
    client.execute(
        "DELETE FROM projects WHERE id = $1",
        &[&Uuid::parse_str("00000000-0000-0000-0000-000000000000")?],
    )?;
    let seed_error = SchemaRunner::new(&mut client, "public")?
        .verify()
        .expect_err("seed drift must fail verification");
    assert!(seed_error.to_string().contains("seed"));
    client.batch_execute("ROLLBACK")?;

    client.batch_execute("BEGIN")?;
    client.execute(
        "UPDATE schema_migrations SET checksum = 'bad' WHERE version = 420",
        &[],
    )?;
    let receipt_error = SchemaRunner::new(&mut client, "public")?
        .verify()
        .expect_err("bookkeeping drift must fail verification");
    assert!(receipt_error.to_string().contains("receipt"));
    client.batch_execute("ROLLBACK")?;
    Ok(())
}

#[test]
fn guard_test_rejects_a_database_newer_than_the_embedded_runner() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::new(&mut client, "public")?
        .with_catalog_lock_wait(
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
        )
        .apply()?;
    let future_version = schema_identity().latest_asset.version + 1;
    client.execute(
        "INSERT INTO schema_migrations(version, filename, checksum) VALUES ($1, $2, $3)",
        &[
            &future_version,
            &format!("{future_version}_future.sql"),
            &"f".repeat(64),
        ],
    )?;

    let error = SchemaRunner::new(&mut client, "public")?
        .with_catalog_lock_wait(
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
        )
        .apply()
        .expect_err("older runner must reject newer database");
    assert!(error.to_string().contains("newer than this runner"));
    Ok(())
}

#[test]
fn baseline_supports_machine_owned_attachments_and_prune_rows() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::new(&mut client, "public")?
        .with_catalog_lock_wait(
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
        )
        .apply()?;
    client.batch_execute(
        "
        INSERT INTO users (id, email, name, password_hash)
        VALUES ('99999999-9999-4999-8999-999999999999', 'schema@test.local', 'schema-test', 'x');
        INSERT INTO machines (id, hostname, owner_user_id)
        VALUES (
            'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa',
            'migration-test',
            '99999999-9999-4999-8999-999999999999'
        );
        INSERT INTO projects (id, name)
        VALUES ('bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb', 'migration-test');
        INSERT INTO sessions (id, external_id, machine_id, source, project_id)
        VALUES (
            'cccccccc-cccc-4ccc-8ccc-cccccccccccc',
            'migration-test',
            'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa',
            'test',
            'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb'
        );
        INSERT INTO chat_attachments (
            id, machine_id, project_id, target_session_id, filename, mime_type, size_bytes,
            local_path
        ) VALUES (
            'dddddddd-dddd-4ddd-8ddd-dddddddddddd',
            'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa',
            'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb',
            'cccccccc-cccc-4ccc-8ccc-cccccccccccc',
            'chat.txt', 'text/plain', 4, '/tmp/chat.txt'
        );
        INSERT INTO comms_channels (id, channel_type, name)
        VALUES ('eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee', 'test', 'migration-test');
        INSERT INTO comms_messages (id, channel_id, direction, content, session_id)
        VALUES (
            'ffffffff-ffff-4fff-8fff-ffffffffffff',
            'eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee',
            'inbound', 'test', 'cccccccc-cccc-4ccc-8ccc-cccccccccccc'
        );
        INSERT INTO comms_attachments (id, machine_id, message_id, filename, local_path)
        VALUES (
            '11111111-1111-4111-8111-111111111111',
            'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa',
            'ffffffff-ffff-4fff-8fff-ffffffffffff',
            'comms.txt', '/tmp/comms.txt'
        );
        ",
    )?;

    for table in ["chat_attachments", "comms_attachments"] {
        let machine_id: String = client
            .query_one(&format!("SELECT machine_id::text FROM {table}"), &[])?
            .get(0);
        assert_eq!(machine_id, "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa");
    }
    client.batch_execute(
        "
        INSERT INTO code_index_prune_dirty_projects (
            machine_id, project_id, root_path, reason
        ) VALUES
            (
                'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa',
                'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb',
                '/machine-a/project', 'test'
            );
        INSERT INTO machines (id, hostname, owner_user_id)
        VALUES (
            '22222222-2222-4222-8222-222222222222',
            'migration-test-2',
            '99999999-9999-4999-8999-999999999999'
        );
        INSERT INTO code_index_prune_dirty_projects (
            machine_id, project_id, root_path, reason
        ) VALUES
            (
                '22222222-2222-4222-8222-222222222222',
                'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb',
                '/machine-b/project', 'test'
            );
        ",
    )?;
    let count: i64 = client
        .query_one("SELECT count(*) FROM code_index_prune_dirty_projects", &[])?
        .get(0);
    assert_eq!(count, 2);
    Ok(())
}
