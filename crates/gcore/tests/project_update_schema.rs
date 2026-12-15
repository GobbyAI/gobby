use std::env;

use gobby_core::schema::SchemaRunner;
use postgres::error::SqlState;
use uuid::Uuid;

use super::{DATABASE_TEST_LOCK, ScratchDatabase, database_url_from};

#[test]
fn schema_witness_is_private_and_expand_only() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let url = database_url_from(&|name| env::var(name).ok())?;
    let (_database, mut client) = ScratchDatabase::create(&url)?;
    SchemaRunner::new(&mut client, "public")?
        .with_catalog_lock_wait(
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
        )
        .apply()?;

    let project = Uuid::new_v4();
    let mut reader = client.transaction()?;
    reader.batch_execute("SET LOCAL ROLE gobby_daemon_runtime")?;
    reader.execute(
        "INSERT INTO public.projects (id, name) VALUES ($1, 'Fixture project')",
        &[&project],
    )?;
    let row = reader.query_one(
        "SELECT id, name, created_at IS NOT NULL, updated_at IS NOT NULL, deleted_at IS NULL
         FROM public.projects WHERE id = $1",
        &[&project],
    )?;
    assert_eq!(row.get::<_, Uuid>(0), project);
    assert_eq!(row.get::<_, String>(1), "Fixture project");
    assert!((2..=4).all(|index| row.get::<_, bool>(index)));
    reader.commit()?;

    let present: bool = client
        .query_one(
            "SELECT to_regclass('public.project_file_mutations') IS NOT NULL",
            &[],
        )?
        .get(0);
    assert!(
        present,
        "schema must include the private project update witness"
    );

    let grants = client.query(
        "SELECT COALESCE(r.rolname, 'PUBLIC'), a.privilege_type, a.is_grantable
         FROM pg_class c
         CROSS JOIN LATERAL aclexplode(c.relacl) a
         LEFT JOIN pg_roles r ON r.oid = a.grantee
         WHERE c.oid = 'public.project_file_mutations'::regclass AND a.grantee <> c.relowner
         ORDER BY 1, 2",
        &[],
    )?;
    let grants: Vec<(&str, &str, bool)> = grants
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect();
    assert_eq!(
        grants,
        [
            ("gobby_daemon_runtime", "DELETE", false),
            ("gobby_daemon_runtime", "INSERT", false),
            ("gobby_daemon_runtime", "SELECT", false),
        ]
    );

    let operation = Uuid::new_v4();
    let digest = [1_u8; 32].as_slice();
    let insert = "INSERT INTO public.project_file_mutations
                  (operation_id, project_id, candidate_sha256) VALUES ($1, $2, $3)";
    client.batch_execute("SET ROLE gobby_daemon_runtime")?;
    assert_eq!(client.execute(insert, &[&operation, &project, &digest])?, 1);
    let witness = client.query_one(
        "SELECT project_id, candidate_sha256 FROM public.project_file_mutations
         WHERE operation_id = $1",
        &[&operation],
    )?;
    assert_eq!(witness.get::<_, Uuid>(0), project);
    assert_eq!(witness.get::<_, &[u8]>(1), digest);
    assert_eq!(
        client
            .execute(insert, &[&operation, &project, &digest])
            .expect_err("operation IDs must be unique")
            .code(),
        Some(&SqlState::UNIQUE_VIOLATION)
    );
    assert_eq!(
        client
            .execute(insert, &[&Uuid::new_v4(), &project, &[1_u8; 31].as_slice()])
            .expect_err("a witness requires a complete SHA-256 digest")
            .code(),
        Some(&SqlState::CHECK_VIOLATION)
    );
    assert_eq!(
        client.execute(
            "DELETE FROM public.project_file_mutations WHERE operation_id = $1",
            &[&operation],
        )?,
        1
    );
    client.batch_execute("RESET ROLE")?;
    Ok(())
}
